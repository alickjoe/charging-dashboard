"""Volvo GenAI Hub environment presets (CEP/VCN network)."""

from __future__ import annotations

import os
from dataclasses import dataclass

TENANT_ID = "f25493ae-1c98-41d7-8a33-0be75f5fe603"
AUTHORITY = "https://login.microsoftonline.com"


@dataclass(frozen=True)
class GenaihubEnv:
    key: str
    label: str
    base_url: str
    client_id: str
    tenant_id: str = TENANT_ID

    @property
    def scope(self) -> str:
        return f"api://{self.client_id}/user.access openid profile offline_access"

    @property
    def token_url(self) -> str:
        return f"{AUTHORITY}/{self.tenant_id}/oauth2/v2.0/token"

    @property
    def devicecode_url(self) -> str:
        return f"{AUTHORITY}/{self.tenant_id}/oauth2/v2.0/devicecode"


_PRESETS = {
    "qa": ("QA", "https://api-gw.genaihub.qa.volvogroup.net", "a18b5274-e7df-4ae7-a9af-b5d200dd200f"),
    "prd": ("PROD", "https://api-gw.genaihub.prd.volvogroup.net", "4fc1162a-2445-40f9-b3fd-0198e3c4f204"),
}

ENV_KEYS = tuple(_PRESETS)


def get_env(key: str) -> GenaihubEnv:
    if key not in _PRESETS:
        raise ValueError(f"unknown GenAI Hub environment: {key!r}")
    label, base_url, client_id = _PRESETS[key]
    prefix = f"AIDBQUERY_GENAIHUB_{key.upper()}_"
    return GenaihubEnv(
        key=key,
        label=label,
        base_url=(os.environ.get(prefix + "BASE_URL") or base_url).rstrip("/"),
        client_id=os.environ.get(prefix + "CLIENT_ID") or client_id,
    )


def list_envs() -> list[dict]:
    return [
        {"key": k, "label": get_env(k).label, "base_url": get_env(k).base_url}
        for k in ENV_KEYS
    ]


def tls_verify() -> bool:
    return os.environ.get("AIDBQUERY_GENAIHUB_INSECURE_TLS", "").strip().lower() not in ("1", "true", "yes")
