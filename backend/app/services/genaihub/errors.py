"""Structured errors for GenAI Hub authentication."""

from __future__ import annotations


class GenaihubAuthError(RuntimeError):
    """Authentication failure with a stable ``code`` the UI can translate."""

    def __init__(self, code: str, message: str):
        super().__init__(message)
        self.code = code
        self.message = message


class LoginRequired(GenaihubAuthError):
    """No usable token; the user must sign in again from the AI config page."""

    def __init__(self, message: str = "GenAI Hub 登录已失效，请在「AI 配置」页重新登录"):
        super().__init__("LOGIN_REQUIRED", message)


_AADSTS_CODES = {
    "AADSTS50126": "CREDENTIALS",
    "AADSTS50076": "MFA_REQUIRED",
    "AADSTS50079": "MFA_REQUIRED",
    "AADSTS53003": "MFA_REQUIRED",
    "AADSTS500011": "SCOPE_MISMATCH",
    "AADSTS7000218": "CLIENT_UNSUPPORTED",
    "AADSTS700016": "CLIENT_UNSUPPORTED",
    "AADSTS50034": "CREDENTIALS",
    "AADSTS50053": "ACCOUNT_LOCKED",
    "AADSTS50055": "PASSWORD_EXPIRED",
}


def map_aad_error(payload: dict, default: str = "AAD_ERROR") -> GenaihubAuthError:
    """Turn an Entra ID token-endpoint error body into a GenaihubAuthError."""
    desc = str(payload.get("error_description") or payload.get("error") or "unknown error")
    first_line = desc.splitlines()[0][:300]
    for aadsts, code in _AADSTS_CODES.items():
        if desc.startswith(aadsts + ":") or f"{aadsts}:" in desc[:40]:
            return GenaihubAuthError(code, first_line)
    if payload.get("error") == "invalid_grant":
        return GenaihubAuthError("INVALID_GRANT", first_line)
    return GenaihubAuthError(default, first_line)
