"""API routes for LLM configuration management and natural language queries."""

import asyncio
import json
import time
import logging
import uuid

import httpx
from fastapi import APIRouter, HTTPException, Request
from fastapi.responses import StreamingResponse

from app.schemas.llm import (
    LLMConfigResponse,
    LLMConfigCreate,
    LLMConfigUpdate,
    TestLLMResponse,
    NLQueryRequest,
    NLQueryResponse,
    AIQuerySettingsUpdate,
    AIQuerySettingsResponse,
    GenaihubLoginRequest,
    GenaihubLoginResponse,
    GenaihubModel,
    GenaihubStatusResponse,
)
from app.sqlite_store import LLMConfigStore, ConversationStore, SkillStore
from app.services.llm_service import execute_nl_query
from app.services.llm_agent_service import run_agent_stream
from app.services.llm_client import client_verify, error_detail, is_genaihub, send_chat
from app.services.genaihub import catalog as genaihub_catalog
from app.services.genaihub import token_manager
from app.services.genaihub.environments import get_env as get_genaihub_env
from app.services.genaihub.environments import list_envs as list_genaihub_envs
from app.services.genaihub.errors import GenaihubAuthError
from app.services.ai_query_settings import (
    AI_QUERY_SETTINGS_DEFAULTS,
    load_ai_query_settings,
    save_ai_query_settings,
)

logger = logging.getLogger(__name__)

router = APIRouter(tags=["llm"])

# Strong references so fire-and-forget partial-save tasks are not garbage collected
_BACKGROUND_SAVES: set[asyncio.Task] = set()


def _row_to_response(row: dict) -> LLMConfigResponse:
    genaihub = (row.get("provider") or "openai_compatible") == "genaihub"
    return LLMConfigResponse(
        id=row["id"],
        name=row["name"],
        api_base=row["api_base"],
        api_key_masked="" if genaihub else LLMConfigStore.mask_api_key(row["api_key"]),
        model=row["model"],
        temperature=row["temperature"],
        max_tokens=row["max_tokens"],
        is_default=bool(row["is_default"]),
        created_at=row["created_at"],
        updated_at=row["updated_at"],
        provider=row.get("provider") or "openai_compatible",
        genaihub_env=row.get("genaihub_env"),
        auth_mode=row.get("auth_mode"),
        aad_username=row.get("aad_username"),
        has_totp_secret=bool(row.get("aad_totp_secret")),
    )


async def _cleanup_token_cache(env_key: str | None, username: str | None) -> None:
    """Drop a cached GenAI Hub login once no config references it any more."""
    if not env_key or not username:
        return
    key = token_manager.cache_key(env_key, username)
    for r in await LLMConfigStore.list_all():
        if (r.get("provider") == "genaihub"
                and token_manager.cache_key(r.get("genaihub_env") or "", r.get("aad_username") or "") == key):
            return
    await token_manager.logout(env_key, username)


def _validate_genaihub_model(model: str | None) -> None:
    err = genaihub_catalog.validate_model_name(model or "")
    if err:
        raise HTTPException(status_code=400, detail=err)


def _resolve_connections(body: NLQueryRequest) -> list[dict]:
    """Resolve effective connection selections from a query request.

    Prefers `connection_schemas` (multi-DB with per-connection schema filters);
    falls back to the legacy single `connection_name` (all schemas).
    """
    if body.connection_schemas:
        return [c.model_dump() for c in body.connection_schemas]
    if body.connection_name:
        return [{"connection_name": body.connection_name, "schemas": []}]
    raise HTTPException(status_code=400, detail="请至少选择一个数据库连接")


# ─── AI query settings (global, model-agnostic) ────────────────────


@router.get("/api/v1/ai-query-settings", response_model=AIQuerySettingsResponse)
async def get_ai_query_settings():
    """Effective AI-query settings that apply to every model and query."""
    values = await load_ai_query_settings()
    return AIQuerySettingsResponse(
        values=values, defaults=dict(AI_QUERY_SETTINGS_DEFAULTS)
    )


@router.put("/api/v1/ai-query-settings", response_model=AIQuerySettingsResponse)
async def put_ai_query_settings(body: AIQuerySettingsUpdate):
    """Partial update; only the fields present in the request are changed."""
    patch = {name: getattr(body, name) for name in body.model_fields_set}
    values = await save_ai_query_settings(patch)
    return AIQuerySettingsResponse(
        values=values, defaults=dict(AI_QUERY_SETTINGS_DEFAULTS)
    )


# ─── LLM Config CRUD ───────────────────────────────────────────────

@router.get("/api/v1/llm-configs", response_model=list[LLMConfigResponse])
async def list_llm_configs():
    """List all LLM configurations (api_key masked)."""
    rows = await LLMConfigStore.list_all()
    return [_row_to_response(r) for r in rows]


@router.post("/api/v1/llm-configs", response_model=LLMConfigResponse, status_code=201)
async def create_llm_config(body: LLMConfigCreate):
    """Create a new LLM configuration."""
    existing_rows = await LLMConfigStore.list_all()
    for r in existing_rows:
        if r["name"] == body.name:
            raise HTTPException(status_code=409, detail=f"LLM 配置 '{body.name}' 已存在")

    data = body.model_dump()
    if body.provider == "genaihub":
        _validate_genaihub_model(body.model)
        data["api_base"] = get_genaihub_env(body.genaihub_env).base_url
        data["api_key"] = ""
        data["aad_username"] = body.aad_username.strip()
    else:
        for f in ("genaihub_env", "auth_mode", "aad_username", "aad_password", "aad_totp_secret"):
            data[f] = None
    row = await LLMConfigStore.create(data)
    return _row_to_response(row)


@router.put("/api/v1/llm-configs/{config_id}", response_model=LLMConfigResponse)
async def update_llm_config(config_id: int, body: LLMConfigUpdate):
    """Update an LLM configuration."""
    data = {k: v for k, v in body.model_dump().items() if v is not None}
    if not body.clear_totp_secret:
        data.pop("clear_totp_secret", None)
    if not data:
        raise HTTPException(status_code=400, detail="未提供任何更新字段")

    existing = await LLMConfigStore.get_by_id(config_id)
    if not existing:
        raise HTTPException(status_code=404, detail=f"LLM 配置 ID={config_id} 不存在")
    merged = {**existing, **data}
    if merged.get("provider") == "genaihub":
        missing = [f for f in ("genaihub_env", "auth_mode", "aad_username") if not merged.get(f)]
        if not existing.get("aad_password") and not data.get("aad_password"):
            missing.append("aad_password")
        if missing:
            raise HTTPException(status_code=400, detail=f"GenAI Hub 配置缺少字段: {', '.join(missing)}")
        _validate_genaihub_model(merged.get("model"))
        data["api_base"] = get_genaihub_env(merged["genaihub_env"]).base_url
        if existing.get("provider") != "genaihub":
            data["api_key"] = ""
        if "aad_username" in data:
            data["aad_username"] = data["aad_username"].strip()
    elif existing.get("provider") == "genaihub":
        if not merged.get("api_base") or not data.get("api_key"):
            raise HTTPException(status_code=400, detail="切换为 OpenAI 兼容需要填写 api_base 和 api_key")

    row = await LLMConfigStore.update(config_id, data)
    if not row:
        raise HTTPException(status_code=404, detail=f"LLM 配置 ID={config_id} 不存在")
    if existing.get("provider") == "genaihub" and (
            row.get("provider") != "genaihub"
            or row.get("genaihub_env") != existing.get("genaihub_env")
            or (row.get("aad_username") or "").lower() != (existing.get("aad_username") or "").lower()):
        await _cleanup_token_cache(existing.get("genaihub_env"), existing.get("aad_username"))
    return _row_to_response(row)


@router.delete("/api/v1/llm-configs/{config_id}", status_code=204)
async def delete_llm_config(config_id: int):
    """Delete an LLM configuration."""
    existing = await LLMConfigStore.get_by_id(config_id)
    deleted = await LLMConfigStore.delete(config_id)
    if not deleted:
        raise HTTPException(status_code=404, detail=f"LLM 配置 ID={config_id} 不存在")
    if existing and existing.get("provider") == "genaihub":
        await _cleanup_token_cache(existing.get("genaihub_env"), existing.get("aad_username"))


# ─── GenAI Hub (Entra ID) ──────────────────────────────────────────


def _auth_http_error(exc: GenaihubAuthError) -> HTTPException:
    return HTTPException(status_code=400, detail={"code": exc.code, "message": exc.message})


async def _genaihub_row(config_id: int) -> dict:
    row = await LLMConfigStore.get_by_id(config_id)
    if not row:
        raise HTTPException(status_code=404, detail=f"LLM 配置 ID={config_id} 不存在")
    if row.get("provider") != "genaihub":
        raise HTTPException(status_code=400, detail="该配置不是 GenAI Hub 提供商")
    return LLMConfigStore.decrypt_api_key(row)


@router.get("/api/v1/genaihub/environments")
async def genaihub_environments():
    return list_genaihub_envs()


@router.post("/api/v1/genaihub/login", response_model=GenaihubLoginResponse)
async def genaihub_login(body: GenaihubLoginRequest):
    """Explicit sign-in (ROPC or headless-browser device code); returns the model list."""
    username, password, totp = body.username.strip(), body.password, body.totp_secret
    if body.config_id is not None:
        saved = await _genaihub_row(body.config_id)
        username = username or saved.get("aad_username") or ""
        password = password or saved.get("aad_password") or ""
        totp = totp or saved.get("aad_totp_secret") or ""
    try:
        token = await token_manager.login(body.env, body.auth_mode, username, password, totp)
    except GenaihubAuthError as exc:
        raise _auth_http_error(exc)
    models, models_error = [], None
    try:
        models = await genaihub_catalog.list_models(body.env, token.access_token, use_cache=False)
    except Exception as exc:  # noqa: BLE001
        models_error = f"模型目录获取失败: {str(exc)[:300]}"
    return GenaihubLoginResponse(
        account=token.account or username, expires_at=token.expires_at,
        models=models, models_error=models_error,
    )


@router.get("/api/v1/llm-configs/{config_id}/genaihub/status", response_model=GenaihubStatusResponse)
async def genaihub_status(config_id: int):
    row = await _genaihub_row(config_id)
    return GenaihubStatusResponse(**await token_manager.status(row["genaihub_env"], row["aad_username"]))


@router.get("/api/v1/llm-configs/{config_id}/genaihub/models", response_model=list[GenaihubModel])
async def genaihub_models(config_id: int):
    """Model catalog with the existing login (never starts a browser)."""
    row = await _genaihub_row(config_id)
    try:
        token = await token_manager.get_token(row)
        return await genaihub_catalog.list_models(row["genaihub_env"], token)
    except GenaihubAuthError as exc:
        raise _auth_http_error(exc)
    except httpx.HTTPError as exc:
        raise HTTPException(status_code=502, detail=f"模型目录获取失败: {str(exc)[:300]}")


@router.post("/api/v1/llm-configs/{config_id}/genaihub/logout", status_code=204)
async def genaihub_logout(config_id: int):
    row = await _genaihub_row(config_id)
    await token_manager.logout(row["genaihub_env"], row["aad_username"])


@router.post("/api/v1/llm-configs/{config_id}/test", response_model=TestLLMResponse)
async def test_llm_config(config_id: int):
    """Test LLM connectivity by sending a simple chat request."""
    row = await LLMConfigStore.get_by_id(config_id)
    if not row:
        raise HTTPException(status_code=404, detail=f"LLM 配置 ID={config_id} 不存在")

    row = LLMConfigStore.decrypt_api_key(row)
    model = row["model"]

    try:
        start = time.monotonic()
        async with httpx.AsyncClient(timeout=15 if not is_genaihub(row) else 60,
                                     verify=client_verify(row)) as client:
            resp = await send_chat(client, row, {
                "model": model,
                "messages": [{"role": "user", "content": "Hi"}],
                "max_tokens": 5 if not is_genaihub(row) else 16,
            })
        latency = (time.monotonic() - start) * 1000

        if resp.status_code == 200:
            message = f"连接成功 (模型: {model})"
            if is_genaihub(row) and not genaihub_catalog.supports_tools(model):
                message += "；注意：该模型在 chat/completions 上不支持工具调用，不能用于 AI 查询"
            return TestLLMResponse(
                status="ok",
                message=message,
                latency_ms=round(latency, 2),
            )
        else:
            detail = error_detail(row, resp)
            return TestLLMResponse(
                status="error",
                message=f"API 返回错误 ({resp.status_code}): {detail}",
                latency_ms=round(latency, 2),
            )
    except GenaihubAuthError as e:
        return TestLLMResponse(status="error", message=f"GenAI Hub 认证失败 [{e.code}]: {e.message}")
    except httpx.TimeoutException:
        return TestLLMResponse(status="error", message="连接超时")
    except Exception as e:
        return TestLLMResponse(status="error", message=f"连接失败: {str(e)}")


# ─── Natural Language Query ────────────────────────────────────────

@router.post("/api/v1/nl-query", response_model=NLQueryResponse)
async def nl_query(body: NLQueryRequest, request: Request):
    """Execute a natural language query against a database."""
    pools = request.app.state.pools

    # Load LLM config
    llm_row = await LLMConfigStore.get_by_id(body.llm_config_id)
    if not llm_row:
        raise HTTPException(status_code=404, detail=f"LLM 配置 ID={body.llm_config_id} 不存在")
    llm_row = LLMConfigStore.decrypt_api_key(llm_row)

    connections = _resolve_connections(body)

    try:
        result = await execute_nl_query(
            pools=pools,
            connection_name=connections[0]["connection_name"],
            llm_config=llm_row,
            question=body.question,
        )
        return NLQueryResponse(**result)
    except ValueError as e:
        raise HTTPException(status_code=400, detail=str(e))
    except RuntimeError as e:
        raise HTTPException(status_code=502, detail=str(e))


@router.post("/api/v1/nl-query-stream")
async def nl_query_stream(body: NLQueryRequest, request: Request):
    """Execute natural language query with SSE streaming (Agent mode).

    Supports conversation persistence: if conversation_id is provided, loads
    previous messages and continues the conversation. Saves new messages on done.
    """
    pools = request.app.state.pools

    # Request correlation id: every log line of this streaming request carries it
    correlation_id = uuid.uuid4().hex[:12]
    logger.info(
        "[cid=%s] nl_query_stream entry: llm_config_id=%s, question_len=%d, conversation_id=%s",
        correlation_id, body.llm_config_id, len(body.question), body.conversation_id,
    )

    llm_row = await LLMConfigStore.get_by_id(body.llm_config_id)
    if not llm_row:
        raise HTTPException(status_code=404, detail=f"LLM 配置 ID={body.llm_config_id} 不存在")
    llm_row = LLMConfigStore.decrypt_api_key(llm_row)

    connections = _resolve_connections(body)

    # Load history messages if continuing a conversation
    history_messages = []
    conversation_id = body.conversation_id
    conv = None
    if conversation_id:
        conv = await ConversationStore.get_by_id(conversation_id)
        if not conv:
            raise HTTPException(status_code=404, detail=f"会话 ID={conversation_id} 不存在")
        history_messages = await ConversationStore.get_latest_raw_messages(conversation_id)

    # Resolve the skills that apply to THIS request. An explicit list always
    # wins (empty list = explicitly no skills); only when the field is omitted
    # do we fall back to the conversation's bound skills.
    effective_skill_ids: list[int] = []
    if body.skill_ids is not None:
        for sid in body.skill_ids:
            if sid not in effective_skill_ids:
                effective_skill_ids.append(sid)
    elif conv is not None:
        effective_skill_ids = list(conv.get("bound_skill_ids") or [])
    logger.info("[cid=%s] effective skill_ids=%s", correlation_id, effective_skill_ids)

    # Load skill prompts for the effective skills
    skill_prompts: list[str] | None = None
    if effective_skill_ids:
        skill_rows = await SkillStore.get_by_ids(effective_skill_ids)
        logger.info("[cid=%s] NL query with skill_ids=%s, loaded %d skill(s)", correlation_id, effective_skill_ids, len(skill_rows))
        prompt_parts: list[str] = []
        for s in skill_rows:
            sp = s.get("system_prompt", "").strip()
            ut = s.get("user_prompt_template", "").strip()
            if sp:
                prompt_parts.append(sp)
                logger.info("[cid=%s]   Skill '%s': system_prompt loaded (%d chars)", correlation_id, s["name"], len(sp))
            if ut:
                prompt_parts.append(ut)
                logger.info("[cid=%s]   Skill '%s': user_prompt_template loaded (%d chars)", correlation_id, s["name"], len(ut))
        if not prompt_parts:
            logger.warning("[cid=%s]   No prompt content found in selected skills (both system_prompt and user_prompt_template are empty)!", correlation_id)
        skill_prompts = prompt_parts if prompt_parts else None

    if conversation_id is None:
        # Pre-create conversation so we can return its ID in the done event
        conv = await ConversationStore.create(
            connection_name=connections[0]["connection_name"],
            llm_config_id=body.llm_config_id,
            title="",
            connection_schemas=json.dumps(connections, ensure_ascii=False),
            skill_ids=json.dumps(effective_skill_ids),
        )
        conversation_id = conv["id"]

    async def event_generator():
        collected_blocks: list[dict] = []
        final_llm_time = None
        final_conversation_messages = None
        done_sse_str: str | None = None
        gen_started = time.monotonic()
        # Guards against double-persisting this exchange when a client
        # disconnect lands exactly while the normal persist is running.
        persist_state = {"normal_started": False, "normal_done": False}

        async def persist_exchange(partial: bool, note: str | None = None) -> None:
            """Persist the user question + assistant blocks for this exchange.

            ``partial=True`` is used when the stream ended abnormally (client
            disconnect, internal error): whatever streamed so far is kept so
            the user can continue the conversation from that point. Raw
            messages are intentionally left empty in that case — a
            half-finished tool-call sequence must never leak into the next
            request's LLM context.
            """
            raw_msgs_json = "[]" if partial else json.dumps(final_conversation_messages or [], ensure_ascii=False)
            blocks = list(collected_blocks)
            if note:
                blocks.append({"type": "error", "content": note})
            blocks_json = json.dumps(blocks, ensure_ascii=False)
            skill_ids_json = json.dumps(effective_skill_ids)

            current_conv = await ConversationStore.get_by_id(conversation_id)
            if current_conv and not current_conv.get("title"):
                title = body.question[:30] if len(body.question) > 30 else body.question
                await ConversationStore.update_title(conversation_id, title)

            await ConversationStore.add_message(
                conversation_id=conversation_id,
                role="user",
                question=body.question,
                answer_blocks="[]",
                llm_time_ms=None,
                raw_messages=raw_msgs_json,
                skill_ids=skill_ids_json,
            )
            await ConversationStore.add_message(
                conversation_id=conversation_id,
                role="assistant",
                question="",
                answer_blocks=blocks_json,
                llm_time_ms=None if partial else final_llm_time,
                raw_messages=raw_msgs_json,
                skill_ids=skill_ids_json,
            )
            # Keep the conversation binding in sync with what this request
            # actually used (backstop for a failed/omitted frontend PATCH).
            await ConversationStore.update_skill_ids(conversation_id, skill_ids_json)

        def schedule_partial_save(reason: str) -> None:
            """Persist what streamed so far after an abnormal stream end.

            Runs as a detached task because awaiting inside a cancelled or
            closing async generator is not allowed. Skipped when the normal
            persist already started (the exchange is being written anyway and
            writing it twice would duplicate rows).
            """
            if persist_state["normal_started"]:
                logger.info(
                    "[cid=%s] stage=partial_persist skipped (normal persist already started)", correlation_id,
                )
                return

            async def _save():
                try:
                    await persist_exchange(
                        partial=True,
                        note=f"⚠️ {reason}，以上为部分结果；可继续提问接着分析。",
                    )
                    logger.info(
                        "[cid=%s] stage=partial_persist saved %d block(s) after abnormal stream end",
                        correlation_id, len(collected_blocks),
                    )
                except Exception:
                    logger.exception("[cid=%s] stage=partial_persist failed", correlation_id)

            task = asyncio.create_task(_save())
            _BACKGROUND_SAVES.add(task)
            task.add_done_callback(_BACKGROUND_SAVES.discard)

        # Global (model-agnostic) AI-query settings: rounds cap, token budget,
        # request timeout, result-row cap, auto-continue and history window.
        ai_settings = await load_ai_query_settings()

        try:
            # Announce the conversation id immediately: the UI can attach the
            # running stream (and the user can find the conversation in the
            # sidebar) even if the query later dies or the client leaves.
            yield f"data: {json.dumps({'type': 'conversation', 'conversation_id': conversation_id}, ensure_ascii=False)}\n\n"

            async for sse_str in run_agent_stream(
                pools=pools,
                connections=connections,
                llm_config=llm_row,
                question=body.question,
                history_messages=history_messages if history_messages else None,
                language=body.language,
                skill_prompts=skill_prompts,
                correlation_id=correlation_id,
                settings=ai_settings,
            ):
                if sse_str.startswith("data: "):
                    try:
                        event = json.loads(sse_str[6:])
                        if event.get("type") == "done":
                            final_llm_time = event.get("llm_time_ms")
                            final_conversation_messages = event.get("conversation_messages")
                            # The final conclusion also streamed as think events.
                            # Trim it off the last think block and persist it once
                            # as a dedicated "summary" block so history matches the
                            # live view (conclusion shown exactly once).
                            done_msg = str(event.get("message") or "").strip()
                            if (
                                done_msg
                                and collected_blocks
                                and collected_blocks[-1].get("type") == "think"
                            ):
                                last_content = str(collected_blocks[-1].get("content") or "").rstrip()
                                if last_content.endswith(done_msg):
                                    trimmed = last_content[: len(last_content) - len(done_msg)].rstrip()
                                    if trimmed:
                                        collected_blocks[-1]["content"] = trimmed
                                    else:
                                        collected_blocks.pop()
                            if done_msg:
                                collected_blocks.append({"type": "summary", "content": done_msg})
                            # Inject conversation_id and defer yielding until after DB save
                            event["conversation_id"] = conversation_id
                            done_sse_str = f"data: {json.dumps(event, ensure_ascii=False)}\n\n"
                            break  # exit loop, persist messages, then yield done
                        etype = event.get("type", "")
                        if etype in ("think", "sql", "result", "error"):
                            # Merge consecutive think blocks to avoid content fragmentation
                            if etype == "think" and collected_blocks and collected_blocks[-1].get("type") == "think":
                                collected_blocks[-1]["content"] = (
                                    collected_blocks[-1].get("content", "") +
                                    event.get("content", "")
                                )
                            else:
                                collected_blocks.append(event)
                    except (json.JSONDecodeError, KeyError) as e:
                        logger.debug("[cid=%s] skipping malformed SSE event: %s", correlation_id, e)

                yield sse_str
        except asyncio.CancelledError:
            # Client disconnected / navigated away mid-stream: save the partial
            # exchange (detached task), then let cancellation propagate.
            logger.warning(
                "[cid=%s] stage=agent_stream client disconnected, duration_ms=%.1f",
                correlation_id,
                (time.monotonic() - gen_started) * 1000,
            )
            schedule_partial_save("连接中断")
            raise
        except GeneratorExit:
            schedule_partial_save("连接中断")
            raise
        except Exception:
            logger.exception(
                "[cid=%s] stage=agent_stream unexpected failure, duration_ms=%.1f",
                correlation_id,
                (time.monotonic() - gen_started) * 1000,
            )
            # Keep whatever streamed before the failure so nothing is lost.
            try:
                await persist_exchange(partial=True, note="查询过程中发生内部错误，以上为部分结果")
            except Exception:
                logger.exception("[cid=%s] stage=persist partial (internal error) failed", correlation_id)
            yield f"data: {json.dumps({'type': 'error', 'message': '查询过程中发生内部错误，请稍后重试', 'correlation_id': correlation_id}, ensure_ascii=False)}\n\n"
            yield f"data: {json.dumps({'type': 'done', 'message': ''}, ensure_ascii=False)}\n\n"
            return

        # Persist the finished exchange, then deliver the deferred done event —
        # the frontend will see messages once it reloads the conversation.
        persist_state["normal_started"] = True
        try:
            await persist_exchange(partial=False)
            persist_state["normal_done"] = True
        except Exception:
            logger.exception(
                "[cid=%s] stage=persist failed, duration_ms=%.1f",
                correlation_id,
                (time.monotonic() - gen_started) * 1000,
            )
            yield f"data: {json.dumps({'type': 'error', 'message': '查询结果保存失败，请检查服务日志', 'correlation_id': correlation_id}, ensure_ascii=False)}\n\n"
            return

        # Now yield the done event
        if done_sse_str:
            yield done_sse_str

    return StreamingResponse(
        event_generator(),
        media_type="text/event-stream",
        headers={
            "Cache-Control": "no-cache",
            "Connection": "keep-alive",
            "X-Accel-Buffering": "no",
        },
    )
