"""Entra ID token acquisition for GenAI Hub: ROPC, refresh, device code + browser."""

from __future__ import annotations

import asyncio
import base64
import json
import logging
import threading
import time
from dataclasses import dataclass

import httpx

from .entra_browser import DeviceCodeBrowserLogin
from .environments import GenaihubEnv
from .errors import GenaihubAuthError, map_aad_error

logger = logging.getLogger(__name__)

DEVICE_LOGIN_TIMEOUT_S = 180


@dataclass
class TokenSet:
    access_token: str
    expires_at: float
    refresh_token: str = ""
    account: str = ""


def _account_from_jwt(token: str) -> str:
    try:
        payload = token.split(".")[1]
        payload += "=" * (-len(payload) % 4)
        claims = json.loads(base64.urlsafe_b64decode(payload))
        return str(claims.get("upn") or claims.get("preferred_username") or claims.get("unique_name") or "")
    except Exception:  # noqa: BLE001
        return ""


def _to_token_set(payload: dict, previous_refresh: str = "") -> TokenSet:
    access = payload["access_token"]
    return TokenSet(
        access_token=access,
        expires_at=time.time() + int(payload.get("expires_in") or 3600),
        refresh_token=payload.get("refresh_token") or previous_refresh,
        account=_account_from_jwt(access),
    )


async def _post_token(env: GenaihubEnv, data: dict) -> dict:
    async with httpx.AsyncClient(timeout=30) as client:
        resp = await client.post(env.token_url, data=data)
    try:
        return {"_status": resp.status_code, **resp.json()}
    except ValueError:
        return {"_status": resp.status_code, "error": "invalid_response", "error_description": resp.text[:300]}


async def ropc_login(env: GenaihubEnv, username: str, password: str) -> TokenSet:
    payload = await _post_token(env, {
        "grant_type": "password",
        "client_id": env.client_id,
        "username": username,
        "password": password,
        "scope": env.scope,
    })
    if "access_token" not in payload:
        raise map_aad_error(payload)
    return _to_token_set(payload)


async def refresh(env: GenaihubEnv, refresh_token: str) -> TokenSet:
    payload = await _post_token(env, {
        "grant_type": "refresh_token",
        "client_id": env.client_id,
        "refresh_token": refresh_token,
        "scope": env.scope,
    })
    if "access_token" not in payload:
        raise map_aad_error(payload)
    return _to_token_set(payload, previous_refresh=refresh_token)


async def device_code_browser_login(
    env: GenaihubEnv,
    username: str,
    password: str,
    totp_secret: str = "",
    timeout_s: int = DEVICE_LOGIN_TIMEOUT_S,
) -> TokenSet:
    """Start a device-code flow and let a headless browser approve it."""
    async with httpx.AsyncClient(timeout=30) as client:
        resp = await client.post(env.devicecode_url, data={"client_id": env.client_id, "scope": env.scope})
    dc = resp.json()
    if "device_code" not in dc:
        raise map_aad_error(dc, default="DEVICE_CODE")

    done = threading.Event()
    browser = DeviceCodeBrowserLogin(username, password, totp_secret, timeout_s=timeout_s)
    browser_task = asyncio.create_task(asyncio.to_thread(
        browser.run, dc["verification_uri"], dc["user_code"], done.is_set,
    ))

    interval = int(dc.get("interval") or 5)
    deadline = time.monotonic() + min(timeout_s, int(dc.get("expires_in") or timeout_s)) + 10
    browser_finished_at: float | None = None
    try:
        while time.monotonic() < deadline:
            await asyncio.sleep(interval)
            payload = await _post_token(env, {
                "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
                "client_id": env.client_id,
                "device_code": dc["device_code"],
            })
            if "access_token" in payload:
                done.set()
                return _to_token_set(payload)
            err = payload.get("error")
            if err == "slow_down":
                interval += 5
            elif err != "authorization_pending":
                raise map_aad_error(payload, default="DEVICE_CODE")

            if browser_task.done():
                exc = browser_task.exception()
                if exc is not None:
                    raise exc
                # The browser saw the success page; the token usually follows
                # within one or two polls.
                browser_finished_at = browser_finished_at or time.monotonic()
                if time.monotonic() - browser_finished_at > 30:
                    raise GenaihubAuthError("TIMEOUT", "浏览器已完成登录，但未能取到 token")
        raise GenaihubAuthError("TIMEOUT", f"Device code 登录在 {timeout_s} 秒内未完成")
    finally:
        done.set()
        if not browser_task.done():
            try:
                await asyncio.wait_for(asyncio.shield(browser_task), timeout=15)
            except Exception:  # noqa: BLE001
                pass
