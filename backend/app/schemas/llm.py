"""Pydantic schemas for LLM configuration and queries."""

from datetime import datetime
from typing import Literal, Optional

from pydantic import BaseModel, Field, model_validator

Provider = Literal["openai_compatible", "genaihub"]
GenaihubEnvKey = Literal["qa", "prd"]
AuthMode = Literal["ropc", "device_browser"]


class LLMConfigResponse(BaseModel):
    id: int
    name: str
    api_base: str
    api_key_masked: str  # e.g. "sk-...xxxx"
    model: str
    temperature: float
    max_tokens: int
    is_default: bool
    created_at: str
    updated_at: str
    provider: str = "openai_compatible"
    genaihub_env: Optional[str] = None
    auth_mode: Optional[str] = None
    aad_username: Optional[str] = None
    has_totp_secret: bool = False


class LLMConfigCreate(BaseModel):
    name: str
    api_base: str = ""
    api_key: str = ""
    model: str = "gpt-4o"
    temperature: float = Field(default=0.1, ge=0, le=2)
    max_tokens: int = Field(default=4096, ge=1, le=32768)
    is_default: bool = False
    provider: Provider = "openai_compatible"
    genaihub_env: Optional[GenaihubEnvKey] = None
    auth_mode: Optional[AuthMode] = None
    aad_username: Optional[str] = None
    aad_password: Optional[str] = None
    aad_totp_secret: Optional[str] = None

    @model_validator(mode="after")
    def _check_provider_fields(self):
        if self.provider == "genaihub":
            missing = [f for f in ("genaihub_env", "auth_mode", "aad_username", "aad_password")
                       if not getattr(self, f)]
            if missing:
                raise ValueError(f"GenAI Hub 配置缺少字段: {', '.join(missing)}")
        else:
            if not self.api_base or not self.api_key:
                raise ValueError("OpenAI 兼容配置需要填写 api_base 和 api_key")
        return self


class LLMConfigUpdate(BaseModel):
    name: Optional[str] = None
    api_base: Optional[str] = None
    api_key: Optional[str] = None
    model: Optional[str] = None
    temperature: Optional[float] = Field(default=None, ge=0, le=2)
    max_tokens: Optional[int] = Field(default=None, ge=1, le=32768)
    is_default: Optional[bool] = None
    provider: Optional[Provider] = None
    genaihub_env: Optional[GenaihubEnvKey] = None
    auth_mode: Optional[AuthMode] = None
    aad_username: Optional[str] = None
    aad_password: Optional[str] = None
    aad_totp_secret: Optional[str] = None
    clear_totp_secret: bool = False


class GenaihubLoginRequest(BaseModel):
    env: GenaihubEnvKey
    auth_mode: AuthMode
    username: str = ""
    password: str = ""
    totp_secret: str = ""
    # Fill blank credentials from this saved config (edit form leaves them empty).
    config_id: Optional[int] = None


class GenaihubModel(BaseModel):
    name: str
    onprem: bool = False
    supports_tools: bool = True
    max_output_tokens: Optional[int] = None


class GenaihubLoginResponse(BaseModel):
    account: str
    expires_at: float
    models: list[GenaihubModel] = []
    models_error: Optional[str] = None


class GenaihubStatusResponse(BaseModel):
    logged_in: bool
    account: str = ""
    expires_at: Optional[float] = None
    last_error_code: Optional[str] = None
    last_error_message: Optional[str] = None


class AIQuerySettingsUpdate(BaseModel):
    """Partial update for app-level (model-agnostic) AI query settings.

    Field presence matters: omitted fields are left untouched, while an
    explicit ``max_tokens: null`` clears the global override so each model
    falls back to its own ``max_tokens``.
    """

    max_rounds: Optional[int] = Field(default=None, ge=1, le=2000)
    max_tokens: Optional[int] = Field(default=None, ge=1, le=32768)
    request_timeout_sec: Optional[int] = Field(default=None, ge=10, le=1800)
    max_result_rows: Optional[int] = Field(default=None, ge=10, le=1000)
    auto_continue_rounds: Optional[int] = Field(default=None, ge=0, le=5)
    max_history_messages: Optional[int] = Field(default=None, ge=0, le=200)
    max_tool_calls: Optional[int] = Field(default=None, ge=10, le=3000)
    max_query_seconds: Optional[int] = Field(default=None, ge=60, le=7200)


class AIQuerySettingsResponse(BaseModel):
    values: dict
    defaults: dict


class TestLLMResponse(BaseModel):
    status: str  # "ok" | "error"
    message: str
    latency_ms: float = 0


class ConnectionSchemaSelection(BaseModel):
    """A selected database connection with optional schema filtering.

    Empty ``schemas`` means all schemas of that connection participate.
    """
    connection_name: str
    schemas: list[str] = []


class NLQueryRequest(BaseModel):
    # Backward compatible single-connection field (kept for older clients)
    connection_name: Optional[str] = None
    # Multi-connection selection with per-connection schema filtering
    connection_schemas: Optional[list[ConnectionSchemaSelection]] = None
    llm_config_id: int
    question: str = Field(..., min_length=1, max_length=2000)
    conversation_id: Optional[int] = None
    language: str = "en"  # UI language for AI response: 'en' or 'zh'
    skill_ids: Optional[list[int]] = None  # Skill IDs to augment system prompt


class NLQueryResponse(BaseModel):
    sql: str
    columns: list[str]
    rows: list[list]
    execution_time_ms: float
    llm_call_time_ms: float
    cannot_answer: Optional[str] = None
