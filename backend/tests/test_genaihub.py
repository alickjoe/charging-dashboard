import asyncio
import json
import time

import httpx
import pytest
import respx

from app.services import llm_client
from app.services.genaihub import catalog, oauth, token_manager
from app.services.genaihub.entra_browser import totp_now
from app.services.genaihub.environments import get_env
from app.services.genaihub.errors import GenaihubAuthError, LoginRequired, map_aad_error
from app.sqlite_store import AadTokenCacheStore, init_db

QA = get_env("qa")


def _jwt(upn="user@volvo.com") -> str:
    import base64
    payload = base64.urlsafe_b64encode(json.dumps({"upn": upn}).encode()).decode().rstrip("=")
    return f"h.{payload}.s"


def _token_payload(rt="rt-1", expires_in=3600):
    return {"access_token": _jwt(), "refresh_token": rt, "expires_in": expires_in}


def _cfg(model="gaih-gpt-5-1", mode="ropc"):
    return {
        "provider": "genaihub", "genaihub_env": "qa", "auth_mode": mode,
        "aad_username": "User@volvo.com", "aad_password": "pw", "model": model,
    }


@pytest.fixture(autouse=True)
def _reset_state():
    asyncio.run(init_db())
    token_manager._states.clear()
    token_manager._locks.clear()
    llm_client._learned_no_temperature.clear()
    asyncio.run(AadTokenCacheStore.delete(token_manager.cache_key("qa", "user@volvo.com")))
    yield


# ── llm_client ───────────────────────────────────────────────────────


def test_openai_compatible_request_unchanged():
    cfg = {"provider": "openai_compatible", "api_base": "https://x/v1/", "api_key": "sk-1", "model": "m"}
    body = {"model": "m", "max_tokens": 5, "temperature": 0.1}
    url, headers, payload = asyncio.run(llm_client.build_chat_request(cfg, body))
    assert url == "https://x/v1/chat/completions"
    assert headers["Authorization"] == "Bearer sk-1"
    assert payload is body


@pytest.mark.parametrize("model,path", [
    ("gaih-gpt-5-1", "/openai/v1/chat/completions"),
    ("granite-4.0-h-small", "/onprem/v1/chat/completions"),
])
def test_genaihub_routing_and_param_rewrite(model, path):
    token_manager._state(token_manager.cache_key("qa", "user@volvo.com")).token = oauth.TokenSet(
        "tok", time.time() + 3600)
    url, headers, payload = asyncio.run(llm_client.build_chat_request(
        _cfg(model), {"model": model, "max_tokens": 64, "temperature": 0.1}))
    assert url == QA.base_url + path
    assert headers["Authorization"] == "Bearer tok"
    assert payload == {"model": model, "max_completion_tokens": 64, "temperature": 0.1}


def test_gpt6_drops_temperature():
    token_manager._state(token_manager.cache_key("qa", "user@volvo.com")).token = oauth.TokenSet(
        "tok", time.time() + 3600)
    _, _, payload = asyncio.run(llm_client.build_chat_request(
        _cfg("gaih-gpt-6-sol"), {"max_tokens": 1, "temperature": 0.1}))
    assert "temperature" not in payload


@respx.mock
def test_send_chat_retries_after_401_and_temperature_400():
    token_manager._state(token_manager.cache_key("qa", "user@volvo.com")).token = oauth.TokenSet(
        "old", time.time() + 3600, refresh_token="rt-0")
    respx.post(QA.token_url).mock(return_value=httpx.Response(200, json=_token_payload("rt-2")))
    route = respx.post(QA.base_url + "/openai/v1/chat/completions").mock(side_effect=[
        httpx.Response(401, json={"error": {"message": "bad token"}}),
        httpx.Response(400, json={"error": {"message": "Unsupported value: 'temperature' does not support 0.1"}}),
        httpx.Response(200, json={"choices": [{"message": {"content": "OK"}}]}),
    ])

    async def run():
        async with httpx.AsyncClient() as client:
            return await llm_client.send_chat(client, _cfg("gaih-gpt-5-9"), {"temperature": 0.1, "max_tokens": 5})

    resp = asyncio.run(run())
    assert resp.status_code == 200
    last = json.loads(route.calls[-1].request.content)
    assert "temperature" not in last
    assert route.calls[-1].request.headers["Authorization"] != "Bearer old"


# ── token_manager ────────────────────────────────────────────────────


@respx.mock
def test_get_token_reuses_then_refreshes_near_expiry():
    key = token_manager.cache_key("qa", "user@volvo.com")
    token_manager._state(key).token = oauth.TokenSet("fresh", time.time() + 3600, "rt")
    assert asyncio.run(token_manager.get_token(_cfg())) == "fresh"

    token_manager._state(key).token = oauth.TokenSet("stale", time.time() + 60, "rt")
    route = respx.post(QA.token_url).mock(return_value=httpx.Response(200, json=_token_payload("rt-new")))
    assert asyncio.run(token_manager.get_token(_cfg())) != "stale"
    assert b"grant_type=refresh_token" in route.calls[0].request.content
    assert asyncio.run(AadTokenCacheStore.get(key))["refresh_token"] == "rt-new"


@respx.mock
def test_invalid_grant_falls_back_to_ropc_but_browser_mode_requires_login():
    key = token_manager.cache_key("qa", "user@volvo.com")
    respx.post(QA.token_url).mock(side_effect=[
        httpx.Response(400, json={"error": "invalid_grant", "error_description": "AADSTS70043: expired"}),
        httpx.Response(200, json=_token_payload()),
        httpx.Response(400, json={"error": "invalid_grant", "error_description": "AADSTS70043: expired"}),
    ])
    token_manager._state(key).token = oauth.TokenSet("x", 0, "rt-old")
    assert asyncio.run(token_manager.get_token(_cfg(mode="ropc")))

    token_manager._state(key).token = oauth.TokenSet("x", 0, "rt-old")
    with pytest.raises(LoginRequired):
        asyncio.run(token_manager.get_token(_cfg(mode="device_browser")))
    assert asyncio.run(AadTokenCacheStore.get(key)) is None


@respx.mock
def test_concurrent_get_token_refreshes_once():
    key = token_manager.cache_key("qa", "user@volvo.com")
    token_manager._state(key).token = oauth.TokenSet("x", 0, "rt")
    route = respx.post(QA.token_url).mock(return_value=httpx.Response(200, json=_token_payload()))

    async def run():
        return await asyncio.gather(*[token_manager.get_token(_cfg()) for _ in range(10)])

    tokens = asyncio.run(run())
    assert len(set(tokens)) == 1
    assert route.call_count == 1


def test_aad_error_mapping():
    err = map_aad_error({"error": "invalid_grant", "error_description": "AADSTS50076: Due to ... MFA"})
    assert err.code == "MFA_REQUIRED"
    assert map_aad_error({"error": "invalid_grant", "error_description": "AADSTS70043: x"}).code == "INVALID_GRANT"


# ── device code polling ──────────────────────────────────────────────


@respx.mock
def test_device_code_polling(monkeypatch):
    respx.post(QA.devicecode_url).mock(return_value=httpx.Response(200, json={
        "device_code": "dc", "user_code": "UC", "verification_uri": "https://login.microsoft.com/device",
        "interval": 0, "expires_in": 60}))
    respx.post(QA.token_url).mock(side_effect=[
        httpx.Response(400, json={"error": "authorization_pending"}),
        httpx.Response(400, json={"error": "slow_down"}),
        httpx.Response(200, json=_token_payload()),
    ])
    seen = {}

    def fake_run(self, uri, code, is_done):
        seen["code"] = code
        while not is_done():
            time.sleep(0.01)

    monkeypatch.setattr(oauth.DeviceCodeBrowserLogin, "run", fake_run)
    monkeypatch.setattr(oauth.asyncio, "sleep", _fast_sleep)
    ts = asyncio.run(oauth.device_code_browser_login(QA, "u", "p", timeout_s=30))
    assert ts.account == "user@volvo.com" and seen["code"] == "UC"


@respx.mock
def test_device_code_browser_error_propagates(monkeypatch):
    respx.post(QA.devicecode_url).mock(return_value=httpx.Response(200, json={
        "device_code": "dc", "user_code": "UC", "verification_uri": "u", "interval": 0, "expires_in": 60}))
    respx.post(QA.token_url).mock(return_value=httpx.Response(400, json={"error": "authorization_pending"}))

    def fake_run(self, uri, code, is_done):
        raise GenaihubAuthError("TOTP_MISSING", "no totp")

    monkeypatch.setattr(oauth.DeviceCodeBrowserLogin, "run", fake_run)
    monkeypatch.setattr(oauth.asyncio, "sleep", _fast_sleep)
    with pytest.raises(GenaihubAuthError) as exc:
        asyncio.run(oauth.device_code_browser_login(QA, "u", "p", timeout_s=30))
    assert exc.value.code == "TOTP_MISSING"


_real_sleep = asyncio.sleep


async def _fast_sleep(_seconds):
    await _real_sleep(0.02)


# ── catalog / totp ───────────────────────────────────────────────────


def test_catalog_filter():
    def dep(name, kind="ai-foundry", **caps):
        return {"name": name, "type": kind, "properties": {"capabilities": caps, "provisioningState": "Succeeded"}}

    raw = [
        dep("gaih-gpt-5-1", chatCompletion="true"),
        dep("gaih-gpt-6-sol", chatCompletion="true"),
        dep("gaih-claude-opus-5-5", "ai-foundry-anthropic", chatCompletion="true"),
        dep("gaih-text-embedding-3-small", embeddings="true"),
        dep("gaih-gpt-5.3-codex", chatCompletion="false", responses="true"),
        dep("gaih-gpt-realtime", chatCompletion="true"),
        dep("gaih-o3", chatCompletion="true"),
        dep("granite-4.0-h-small", "external", chatCompletion="true"),
    ]
    models = {m["name"]: m for m in catalog.filter_deployments(raw)}
    assert set(models) == {"gaih-gpt-5-1", "gaih-gpt-6-sol", "granite-4.0-h-small"}
    assert models["granite-4.0-h-small"]["onprem"] is True
    assert models["gaih-gpt-6-sol"]["supports_tools"] is False
    assert catalog.validate_model_name("gaih-claude-opus-5-5")
    assert catalog.validate_model_name("gaih-gpt-5-1") is None


def test_totp_rfc6238_vector():
    # RFC 6238 SHA1 test vector (secret "12345678901234567890").
    assert totp_now("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ", at=59) == "287082"
    assert totp_now("otpauth://totp/x?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&digits=8", at=59) == "94287082"
