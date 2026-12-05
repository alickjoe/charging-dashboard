"""Headless Entra ID sign-in for the OAuth device-code flow.

Ported from alickjoe/smoke-test ``emsp_smoke/auth.py`` (validated on QA,
2026-11-10). Headless Chromium/Edge advertises WebAuthn, which makes Entra ID
prefer passkeys and hang on the native security window. Hiding WebAuthn
pushes AAD to its passwordless prompt, where we choose "Sign in another way ->
Use my password". TOTP remains as a fallback when AAD asks for a code.

Unlike the smoke test this drives ``https://microsoft.com/devicelogin``:
enter the user code, sign in, confirm "Are you trying to sign in to ...?".
The token itself is obtained by the caller polling the token endpoint.

Playwright is an optional dependency and is imported lazily.
"""

from __future__ import annotations

import base64
import hashlib
import hmac
import logging
import os
import re
import struct
import sys
import time
import urllib.parse
from pathlib import Path
from typing import Callable

from .errors import GenaihubAuthError

logger = logging.getLogger(__name__)

WEB_AUTHN_OFF_JS = """
(() => {
  try {
    Object.defineProperty(navigator, 'credentials',
      {get: () => undefined, configurable: true});
  } catch (e) {}
  try {
    Object.defineProperty(window, 'PublicKeyCredential',
      {get: () => undefined, configurable: true});
  } catch (e) {}
})();
"""

_DONE_TEXTS = (
    "you have signed in to",
    "you may now close this window",
    "you can now close this window",
)

_INFO_ALERT_HINTS = (
    "authenticator", "approve", "enter the number", "we sent", "sign-in request",
    "sign in request", "verification code", "text message",
)


# --------------------------------------------------------------------------- TOTP (stdlib)
def totp_now(secret_value: str, at: float | None = None) -> str:
    digits, period, algorithm = 6, 30, "sha1"
    value = (secret_value or "").strip()
    if value.lower().startswith("otpauth://"):
        parsed = urllib.parse.urlparse(value)
        query = urllib.parse.parse_qs(parsed.query)
        value = (query.get("secret") or [""])[0]
        digits = int((query.get("digits") or [6])[0])
        period = int((query.get("period") or [30])[0])
        algorithm = ((query.get("algorithm") or ["SHA1"])[0]).lower()
    cleaned = re.sub(r"\s+", "", value).upper().replace("=", "")
    if len(cleaned) % 8:
        cleaned += "=" * (8 - len(cleaned) % 8)
    key = base64.b32decode(cleaned, casefold=True)
    counter = int((at if at is not None else time.time()) // period)
    digest = {"sha1": hashlib.sha1, "sha256": hashlib.sha256,
              "sha512": hashlib.sha512}[algorithm]
    mac = hmac.new(key, struct.pack(">Q", counter), digest).digest()
    offset = mac[-1] & 0x0F
    code = (struct.unpack(">I", mac[offset:offset + 4])[0] & 0x7FFFFFFF) % (10 ** digits)
    return f"{code:0{digits}d}"


def _seconds_left(period: int = 30) -> float:
    return period - (time.time() % period)


def _browser_channel() -> str | None:
    """Explicit env override > system Edge on Windows > bundled Chromium."""
    channel = os.environ.get("AIDBQUERY_PLAYWRIGHT_CHANNEL", "").strip().lower()
    if channel in ("chromium", "bundled"):
        return None
    if channel:
        return channel
    return "msedge" if sys.platform == "win32" else None


# --------------------------------------------------------------------------- login
class DeviceCodeBrowserLogin:
    def __init__(self, username: str, password: str, totp_secret: str = "",
                 timeout_s: int = 180):
        self.username = username
        self.password = password
        self.totp_secret = totp_secret
        self.timeout_s = timeout_s
        self.steps: list[str] = []
        self.debug_dir = os.environ.get("AIDBQUERY_AAD_DEBUG_DIR", "").strip()

    # -- helpers ----------------------------------------------------------
    def _step(self, page, name: str, note: str = "") -> None:
        host = urllib.parse.urlparse(page.url).netloc
        self.steps.append(name)
        logger.info("aad-browser: %s host=%s%s", name, host, f" ({note})" if note else "")
        if self.debug_dir:
            try:
                Path(self.debug_dir).mkdir(parents=True, exist_ok=True)
                page.screenshot(path=str(Path(self.debug_dir) / f"{len(self.steps):02d}-{name}.png"))
            except Exception:  # noqa: BLE001
                pass

    @staticmethod
    def _body_lower(page, limit: int = 6000) -> str:
        try:
            return page.inner_text("body")[:limit].lower()
        except Exception:  # noqa: BLE001
            return ""

    @staticmethod
    def _visible(page, selectors: list[str]) -> str | None:
        for selector in selectors:
            try:
                locator = page.locator(selector).first
                if locator.count() and locator.is_visible():
                    return selector
            except Exception:  # noqa: BLE001
                continue
        return None

    @staticmethod
    def _click_text(page, texts: list[str], timeout_ms: int = 3000) -> str | None:
        for text in texts:
            try:
                locator = page.get_by_text(text, exact=False)
                for i in range(min(locator.count(), 8)):
                    element = locator.nth(i)
                    try:
                        if element.is_visible():
                            element.click(timeout=timeout_ms)
                            page.wait_for_timeout(2000)
                            return text
                    except Exception:  # noqa: BLE001
                        continue
            except Exception:  # noqa: BLE001
                continue
        return None

    @staticmethod
    def _click_next(page) -> bool:
        for selector in ["#idSIButton9", "#idSubmit_SAOTCC_Continue", "input[type='submit']",
                         "button[type='submit']"]:
            try:
                locator = page.locator(selector).first
                if locator.count() and locator.is_visible():
                    locator.click(timeout=5000)
                    return True
            except Exception:  # noqa: BLE001
                continue
        try:
            page.keyboard.press("Enter")
            return True
        except Exception:  # noqa: BLE001
            return False

    def _aad_error_text(self, page) -> str | None:
        for selector in ["#passwordError", "#usernameError", "#idSpan_SAOTCC_Error",
                         "#otcError", "div[role='alert']"]:
            try:
                locator = page.locator(selector).first
                if locator.count() and locator.is_visible():
                    text = (locator.inner_text() or "").replace("\u200b", "").strip()
                    if not text or len(text) >= 300:
                        continue
                    # role=alert is also used for informational MFA prompts.
                    if selector == "div[role='alert']" and any(
                            k in text.lower() for k in _INFO_ALERT_HINTS):
                        continue
                    return text
            except Exception:  # noqa: BLE001
                continue
        return None

    def _handle_passkey_bridge(self, page) -> bool:
        if "fido/get" in page.url:
            try:
                page.locator("#idBtn_Back").first.click(timeout=5000)
            except Exception:  # noqa: BLE001
                pass
            page.wait_for_timeout(3000)
            self._step(page, "passkey-back")
            return True
        if "bridge/fido" not in page.url:
            return False
        match = re.search(r"cancelUrl=([^&]+)", page.url)
        if not match:
            return False
        page.goto(urllib.parse.unquote(match.group(1)), wait_until="domcontentloaded", timeout=60000)
        page.wait_for_timeout(3000)
        self._step(page, "passkey-bridge-cancelled")
        return True

    # -- main -------------------------------------------------------------
    def run(self, verification_uri: str, user_code: str,
            is_done: Callable[[], bool] = lambda: False) -> None:
        """Drive the device-login page until AAD confirms sign-in.

        ``is_done`` lets the caller stop early once its token poll succeeded.
        Raises GenaihubAuthError on any terminal failure.
        """
        if not self.username or not self.password:
            raise GenaihubAuthError("CONFIG", "未配置账号或密码")
        try:
            from playwright.sync_api import sync_playwright
        except ImportError as exc:
            raise GenaihubAuthError(
                "PLAYWRIGHT_MISSING",
                "运行环境未安装 Playwright（pip install -r requirements-aad-browser.txt）",
            ) from exc

        # A fresh (incognito) context per run: never reuses the user's browser
        # profile/cookies and leaves nothing behind on disk.
        with sync_playwright() as pw:
            channel = _browser_channel()
            try:
                browser = pw.chromium.launch(headless=True, channel=channel)
            except Exception as exc:  # noqa: BLE001
                raise GenaihubAuthError(
                    "BROWSER_MISSING",
                    f"无法启动浏览器（channel={channel or 'chromium'}）：{str(exc).splitlines()[0][:200]}",
                ) from exc
            try:
                context = browser.new_context(locale="en-US", viewport={"width": 1280, "height": 900})
                context.add_init_script(WEB_AUTHN_OFF_JS)
                page = context.new_page()
                self._drive(page, verification_uri, user_code, is_done)
            finally:
                browser.close()

    def _drive(self, page, verification_uri: str, user_code: str,
               is_done: Callable[[], bool]) -> None:
        page.goto(verification_uri, wait_until="domcontentloaded", timeout=60000)
        page.wait_for_timeout(1500)
        self._step(page, "landing")

        deadline = time.time() + self.timeout_s
        code_entered = False
        email_filled = 0
        password_filled = 0
        totp_attempts = 0
        fallback_clicks = 0
        continue_clicks = 0
        route_clicks = 0
        code_clicks = 0
        approve_clicks = 0
        idle_loops = 0

        while time.time() < deadline:
            if is_done():
                self._step(page, "token-received")
                return
            body = self._body_lower(page)
            if any(t in body for t in _DONE_TEXTS):
                self._step(page, "device-signed-in")
                return

            if "bridge/fido" in page.url or "fido/get" in page.url:
                if not self._handle_passkey_bridge(page):
                    raise GenaihubAuthError("PASSKEY_REQUIRED", "Entra ID 要求使用 passkey（FIDO2），没有提供密码/TOTP 方式")
                continue

            error = self._aad_error_text(page)
            if error:
                self._step(page, "aad-error", error)
                if not email_filled and not password_filled:
                    raise GenaihubAuthError("DEVICE_CODE", f"Device code 无效或已过期：{error}")
                if totp_attempts:
                    raise GenaihubAuthError("TOTP_REJECTED", f"验证码被拒绝：{error}")
                raise GenaihubAuthError("CREDENTIALS", f"Entra ID 报错：{error}")

            # 1. device code entry
            otc = self._visible(page, ["#otc", "input[name='otc']"])
            if otc and not code_entered:
                page.fill(otc, user_code)
                self._click_next(page)
                code_entered = True
                page.wait_for_timeout(2500)
                self._step(page, "code-entered")
                continue

            # 2. account picker (cached sessions are never present, but be safe)
            if "pick an account" in body:
                if not self._click_text(page, ["Use another account"]):
                    self._click_text(page, [self.username])
                continue

            # 3. email — AAD keeps a "visible" password input in the DOM on the
            # email page, so key off the email box being empty, not the password box.
            email = self._visible(page, ["#i0116", "input[name='loginfmt']", "input[type='email']"])
            email_empty = False
            if email:
                try:
                    email_empty = not (page.locator(email).first.input_value() or "").strip()
                except Exception:  # noqa: BLE001
                    email_empty = False
            if email and email_empty:
                if email_filled >= 3:
                    raise GenaihubAuthError("AAD_LAYOUT", "多次填写邮箱后仍停留在邮箱页")
                page.fill(email, self.username)
                self._click_next(page)
                email_filled += 1
                page.wait_for_timeout(2500)
                self._step(page, "email")
                continue

            # 4. password — checked before the passwordless route because the
            # password page also carries a "Sign in another way" link.
            pwd = self._visible(page, ["#i0118", "input[name='passwd']", "input[type='password']"])
            if pwd:
                if password_filled >= 2:
                    raise GenaihubAuthError("CREDENTIALS", "密码提交后仍停留在密码页")
                page.fill(pwd, self.password)
                self._click_next(page)
                password_filled += 1
                page.wait_for_timeout(3000)
                self._step(page, "password")
                continue

            # 5. passwordless prompt (before the password) -> password route
            if not password_filled and route_clicks < 3 and (
                    "choose a way to sign in" in body or "sign in another way" in body):
                route_clicks += 1
                if "choose a way to sign in" not in body:
                    self._click_text(page, ["Sign in another way", "Other ways to sign in"])
                if self._click_text(page, ["Use my password", "Use your password", "Use a password"]):
                    self._step(page, "password-route")
                    continue

            # 5b. MFA method list after the password: prefer the verification code
            if password_filled and self.totp_secret and totp_attempts == 0 and code_clicks < 3:
                hit = self._click_text(page, ["Use a verification code",
                                              "Use verification code from mobile app"])
                if hit:
                    code_clicks += 1
                    self._step(page, "verify-method-code")
                    continue

            # 6. TOTP code
            code_input = self._visible(page, ["#idTxtBx_SAOTCC_OTC",
                                              "input[autocomplete='one-time-code']"])
            if code_input and code_entered:
                if not self.totp_secret:
                    raise GenaihubAuthError("TOTP_MISSING", "Entra ID 要求输入验证码，但未配置 TOTP 密钥")
                if totp_attempts >= 3:
                    raise GenaihubAuthError("TOTP_REJECTED", "TOTP 验证码连续 3 次被拒绝")
                if totp_attempts and _seconds_left() < 5:
                    page.wait_for_timeout(int(_seconds_left() * 1000) + 1500)
                page.fill(code_input, totp_now(self.totp_secret))
                self._click_next(page)
                totp_attempts += 1
                page.wait_for_timeout(3000)
                self._step(page, f"totp-{totp_attempts}")
                continue

            # 7. push / number matching -> try to fall back to verification code
            if any(k in body for k in ("approve sign in request", "approve sign-in request",
                                       "enter the number shown", "number matching",
                                       "approve the request", "request wasn't sent")):
                if fallback_clicks < 3:
                    fallback_clicks += 1
                    hit = self._click_text(page, [
                        "I can't use my Microsoft Authenticator app right now",
                        "I can't use my authenticator app right now",
                        "Use a verification code",
                        "Sign in another way",
                        "I want to use a different verification option",
                    ])
                    self._step(page, "mfa-fallback", str(hit))
                    continue
                if password_filled:
                    raise GenaihubAuthError(
                        "NUMBER_MATCHING",
                        "Entra ID 要求 Authenticator 推送/数字匹配，TOTP 无法满足；请在手机上批准或调整账号默认验证方式",
                    )

            if "more information required" in body:
                raise GenaihubAuthError("MFA_SETUP", "账号需要先完成 MFA 设置（More information required）")

            # Device-code anti-phishing page. The request was started by this
            # app for this user, so approve it. The focused default button is
            # "This wasn't me" — never press Enter / #idSIButton9 here.
            if "approve sign-in on another device" in body or "approve sign in on another device" in body:
                if approve_clicks >= 3:
                    raise GenaihubAuthError("AAD_LAYOUT", "多次点击 Approve 后仍停留在确认页")
                approve_clicks += 1
                try:
                    page.get_by_role("button", name=re.compile(r"^\s*approve\s*$", re.I)).first.click(timeout=5000)
                except Exception:  # noqa: BLE001
                    raise GenaihubAuthError("AAD_LAYOUT", "设备登录确认页未找到 Approve 按钮")
                page.wait_for_timeout(3000)
                self._step(page, "device-approve")
                continue

            # 8. verification method picker
            if "verify your identity" in body and self.totp_secret:
                if self._click_text(page, ["Use a verification code", "verification code"]):
                    self._step(page, "verify-method-code")
                    continue

            # 9. "Are you trying to sign in to ...?" / stay signed in / consent
            if ("are you trying to sign in" in body or "stay signed in" in body
                    or "permissions requested" in body):
                if continue_clicks >= 5:
                    raise GenaihubAuthError("AAD_LAYOUT", "确认页反复出现，登录未完成")
                if not self._click_next(page):
                    self._click_text(page, ["Continue", "Yes", "Accept"])
                continue_clicks += 1
                page.wait_for_timeout(2500)
                self._step(page, "confirm")
                continue

            idle_loops += 1
            if self.debug_dir and idle_loops % 20 == 0:
                self._step(page, "waiting")
            page.wait_for_timeout(700)

        raise GenaihubAuthError("TIMEOUT", f"浏览器登录在 {self.timeout_s} 秒内未完成（最后步骤：{self.steps[-1] if self.steps else '-'}）")
