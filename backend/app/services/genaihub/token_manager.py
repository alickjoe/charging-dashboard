"""In-memory access tokens + persisted refresh tokens for GenAI Hub.

One login is shared by every LLM config with the same environment + account.
Access tokens never touch disk; refresh tokens are Fernet-encrypted in SQLite.
The headless browser login is never triggered implicitly by a query — only by
an explicit user action (``login``) — because it takes 15-60 s.
"""

from __future__ import annotations

import asyncio
import logging
import time
from dataclasses import dataclass

from app.sqlite_store import AadTokenCacheStore

from . import oauth
from .environments import get_env
from .errors import GenaihubAuthError, LoginRequired

logger = logging.getLogger(__name__)

REFRESH_MARGIN_S = 300


@dataclass
class _State:
    token: oauth.TokenSet | None = None
    last_error_code: str = ""
    last_error_message: str = ""


_states: dict[str, _State] = {}
_locks: dict[str, asyncio.Lock] = {}


def cache_key(env_key: str, username: str) -> str:
    return f"{env_key}|{(username or '').strip().lower()}"


def _key_of(cfg: dict) -> str:
    return cache_key(cfg.get("genaihub_env") or "", cfg.get("aad_username") or "")


def _lock(key: str) -> asyncio.Lock:
    lock = _locks.get(key)
    if lock is None:
        lock = _locks[key] = asyncio.Lock()
    return lock


def _state(key: str) -> _State:
    return _states.setdefault(key, _State())


def _record_error(key: str, exc: GenaihubAuthError) -> None:
    st = _state(key)
    st.last_error_code, st.last_error_message = exc.code, exc.message


async def _store(key: str, token: oauth.TokenSet) -> None:
    st = _state(key)
    st.token = token
    st.last_error_code = st.last_error_message = ""
    if token.refresh_token:
        await AadTokenCacheStore.put(key, token.refresh_token, token.account)


async def get_token(cfg: dict) -> str:
    """Return a valid access token for a decrypted GenAI Hub config row."""
    key = _key_of(cfg)
    env = get_env(cfg["genaihub_env"])
    async with _lock(key):
        st = _state(key)
        if st.token and st.token.expires_at - time.time() > REFRESH_MARGIN_S:
            return st.token.access_token

        refresh_token = st.token.refresh_token if st.token else ""
        if not refresh_token:
            cached = await AadTokenCacheStore.get(key)
            refresh_token = cached["refresh_token"] if cached else ""
        if refresh_token:
            try:
                token = await oauth.refresh(env, refresh_token)
                await _store(key, token)
                logger.info("genaihub: token refreshed env=%s", env.key)
                return token.access_token
            except GenaihubAuthError as exc:
                logger.warning("genaihub: refresh failed env=%s code=%s", env.key, exc.code)
                if exc.code in ("INVALID_GRANT", "MFA_REQUIRED"):
                    st.token = None
                    await AadTokenCacheStore.delete(key)
                else:
                    _record_error(key, exc)
                    raise

        if cfg.get("auth_mode") == "ropc":
            try:
                token = await oauth.ropc_login(env, cfg["aad_username"], cfg.get("aad_password") or "")
            except GenaihubAuthError as exc:
                _record_error(key, exc)
                raise
            await _store(key, token)
            return token.access_token

        exc = LoginRequired()
        _record_error(key, exc)
        raise exc


async def login(env_key: str, auth_mode: str, username: str, password: str,
                totp_secret: str = "") -> oauth.TokenSet:
    """Explicit interactive login (may start a headless browser)."""
    env = get_env(env_key)
    key = cache_key(env_key, username)
    if not username or not password:
        raise GenaihubAuthError("CONFIG", "请填写账号和密码")
    async with _lock(key):
        try:
            if auth_mode == "ropc":
                token = await oauth.ropc_login(env, username, password)
            elif auth_mode == "device_browser":
                token = await oauth.device_code_browser_login(env, username, password, totp_secret)
            else:
                raise GenaihubAuthError("CONFIG", f"未知登录方式：{auth_mode}")
        except GenaihubAuthError as exc:
            _record_error(key, exc)
            raise
        await _store(key, token)
        logger.info("genaihub: login ok env=%s mode=%s", env_key, auth_mode)
        return token


def invalidate(cfg: dict) -> None:
    """Drop the cached access token (e.g. after a 401); the refresh token stays."""
    st = _states.get(_key_of(cfg))
    if st and st.token:
        st.token.expires_at = 0


async def logout(env_key: str, username: str) -> None:
    key = cache_key(env_key, username)
    async with _lock(key):
        _states.pop(key, None)
        await AadTokenCacheStore.delete(key)


async def status(env_key: str, username: str) -> dict:
    key = cache_key(env_key, username)
    st = _states.get(key) or _State()
    cached = await AadTokenCacheStore.get(key)
    token = st.token
    expires_at = token.expires_at if token and token.expires_at > time.time() else None
    return {
        "logged_in": bool(expires_at or (token and token.refresh_token) or cached),
        "account": (token.account if token else "") or (cached or {}).get("account", ""),
        "expires_at": expires_at,
        "last_error_code": st.last_error_code or None,
        "last_error_message": st.last_error_message or None,
    }
