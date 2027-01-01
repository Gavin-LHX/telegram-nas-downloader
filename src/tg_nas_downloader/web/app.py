from __future__ import annotations

import asyncio
import json
import mimetypes
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Any, Callable

from starlette.applications import Starlette
from starlette.exceptions import HTTPException
from starlette.requests import Request
from starlette.responses import FileResponse, HTMLResponse, JSONResponse, Response, StreamingResponse
from starlette.routing import Route

from ..config import is_web_password_from_env
from .auth import SESSION_COOKIE_NAME, SESSION_HEADER_NAME, SESSION_TTL_SECONDS
from .events import EventHub
from .service import DownloaderService, ServiceError


STATIC_DIR = Path(__file__).resolve().parent / "static"


async def _read_json(request: Request) -> dict[str, Any]:
    try:
        raw = await request.body()
        if not raw:
            return {}
        data = json.loads(raw)
        if not isinstance(data, dict):
            raise ServiceError("请求体必须为 JSON 对象。")
        return data
    except ServiceError:
        raise
    except Exception as exc:
        raise ServiceError("请求体 JSON 格式无效。") from exc


def _query_int(request: Request, name: str, default: int, *, min_val: int | None = None, max_val: int | None = None) -> int:
    raw = request.query_params.get(name)
    if raw is None or raw == "":
        val = default
    else:
        try:
            val = int(raw)
        except ValueError as exc:
            raise ServiceError(f"参数 {name} 必须为整数。") from exc
    if min_val is not None:
        val = max(min_val, val)
    if max_val is not None:
        val = min(max_val, val)
    return val


def _query_bool(request: Request, name: str, default: bool = False) -> bool:
    raw = request.query_params.get(name)
    if raw is None or raw == "":
        return default
    return raw.strip().lower() in {"1", "true", "yes", "on"}


def create_app(service: DownloaderService) -> Starlette:
    @asynccontextmanager
    async def lifespan(_app: Starlette):
        await service.startup()
        try:
            yield
        finally:
            await service.shutdown()

    def _extract_token(request: Request) -> str | None:
        cookie_token = request.cookies.get(SESSION_COOKIE_NAME)
        if cookie_token:
            return cookie_token
        header_token = request.headers.get(SESSION_HEADER_NAME)
        if header_token:
            return header_token.strip()
        auth_header = request.headers.get("authorization", "")
        if auth_header.lower().startswith("bearer "):
            return auth_header[7:].strip()
        query_token = request.query_params.get("auth_token")
        if query_token:
            return query_token.strip()
        return None

    def _set_session_cookie(request: Request, response: Response, token: str) -> None:
        is_https = request.url.scheme == "https" or request.headers.get("x-forwarded-proto") == "https"
        response.set_cookie(
            key=SESSION_COOKIE_NAME,
            value=token,
            max_age=SESSION_TTL_SECONDS,
            httponly=True,
            samesite="lax",
            secure=is_https,
            path="/",
        )

    def _require_auth(request: Request) -> None:
        if not service.auth.enabled:
            return
        token = _extract_token(request)
        if not service.auth.validate_token(token):
            raise HTTPException(status_code=401, detail="需要登录后才能访问。")

    def protected(handler: Callable[[Request], Any]) -> Callable[[Request], Any]:
        async def _wrapped(request: Request) -> Response:
            _require_auth(request)
            return await handler(request)

        return _wrapped

    # ------------------------------------------------------------------
    # Public Health & Auth
    # ------------------------------------------------------------------

    async def health(_request: Request) -> JSONResponse:
        return JSONResponse(
            {
                "ok": True,
                "connection_state": service.connection_state,
                "listener_state": service.listener_state,
                "bot_state": service.bot.state,
            }
        )

    async def auth_status(request: Request) -> JSONResponse:
        token = _extract_token(request)
        return JSONResponse(
            {
                "auth_enabled": service.auth.enabled,
                "authenticated": service.auth.validate_token(token),
                "password_from_env": is_web_password_from_env(),
                "bot_has_token": service.config.bot.has_token,
                "bot_enabled": service.config.bot.enabled,
            }
        )

    async def auth_login(request: Request) -> JSONResponse:
        payload = await _read_json(request)
        password = str(payload.get("password") or "")
        client_ip = request.client.host if request.client else "unknown"
        if service.auth.is_rate_limited(client_ip):
            raise HTTPException(status_code=429, detail="密码错误次数过多，请 5 分钟后再试。")
        if not service.auth.verify_password(password, client_ip=client_ip):
            raise HTTPException(status_code=401, detail="访问密码错误。")

        token = ""
        resp = JSONResponse({"ok": True, "authenticated": True, "token": ""})
        if service.auth.enabled:
            token = service.auth.issue_token(subject="web")
            resp = JSONResponse({"ok": True, "authenticated": True, "token": token})
            _set_session_cookie(request, resp, token)
        return resp

    async def miniapp_auth(request: Request) -> JSONResponse:
        payload = await _read_json(request)
        result = service.authenticate_miniapp(str(payload.get("init_data") or ""))
        resp = JSONResponse(result)
        _set_session_cookie(request, resp, result["token"])
        return resp

    async def auth_logout(_request: Request) -> JSONResponse:
        resp = JSONResponse({"ok": True})
        resp.delete_cookie(key=SESSION_COOKIE_NAME, path="/")
        return resp

    # ------------------------------------------------------------------
    # Overview, Logs & SSE
    # ------------------------------------------------------------------

    async def overview(_request: Request) -> JSONResponse:
        return JSONResponse(service.get_overview())

    async def logs(request: Request) -> JSONResponse:
        limit = _query_int(request, "limit", 200, min_val=1, max_val=200)
        level = request.query_params.get("level")
        return JSONResponse({"items": service.log_handler.recent(limit=limit, level=level)})

    async def events_stream(request: Request) -> StreamingResponse:
        queue = service.hub.subscribe()

        async def _generator():
            try:
                yield EventHub.encode_sse("snapshot", service.get_overview())
                while True:
                    if await request.is_disconnected():
                        break
                    try:
                        event_type, payload = await asyncio.wait_for(queue.get(), timeout=15.0)
                        yield EventHub.encode_sse(event_type, payload)
                    except asyncio.TimeoutError:
                        yield EventHub.encode_sse("heartbeat", {"ok": True})
            except asyncio.CancelledError:
                pass
            finally:
                service.hub.unsubscribe(queue)

        return StreamingResponse(
            _generator(),
            media_type="text/event-stream",
            headers={
                "Cache-Control": "no-cache",
                "Connection": "keep-alive",
                "X-Accel-Buffering": "no",
            },
        )

    # ------------------------------------------------------------------
    # Listener & Telegram Account
    # ------------------------------------------------------------------

    async def listener_start(request: Request) -> JSONResponse:
        scan = _query_bool(request, "scan", False)
        return JSONResponse(await service.start_listener(run_initial_scan=scan))

    async def listener_stop(_request: Request) -> JSONResponse:
        return JSONResponse(await service.stop_listener())

    async def listener_reload(_request: Request) -> JSONResponse:
        return JSONResponse(await service.reload_listener())

    async def telegram_reconnect(_request: Request) -> JSONResponse:
        return JSONResponse(
            await service.connect_telegram(auto_start=service.config.web.auto_start_listener)
        )

    async def telegram_send_code(request: Request) -> JSONResponse:
        payload = await _read_json(request)
        return JSONResponse(await service.send_login_code(str(payload.get("phone") or "")))

    async def telegram_verify_code(request: Request) -> JSONResponse:
        payload = await _read_json(request)
        return JSONResponse(await service.verify_login_code(str(payload.get("code") or "")))

    async def telegram_verify_password(request: Request) -> JSONResponse:
        payload = await _read_json(request)
        return JSONResponse(await service.verify_login_password(str(payload.get("password") or "")))

    async def telegram_qr_start(_request: Request) -> JSONResponse:
        return JSONResponse(await service.start_qr_login())

    async def telegram_qr_status(_request: Request) -> JSONResponse:
        return JSONResponse(service.get_qr_status())

    async def telegram_logout(_request: Request) -> JSONResponse:
        return JSONResponse(await service.logout_telegram())

    # ------------------------------------------------------------------
    # Dialogs, Watched Chats & Backfill
    # ------------------------------------------------------------------

    async def telegram_dialogs(request: Request) -> JSONResponse:
        refresh = _query_bool(request, "refresh", False)
        limit = _query_int(request, "limit", 200, min_val=1, max_val=500)
        return JSONResponse(await service.list_dialogs(refresh=refresh, limit=limit))

    async def update_chats(request: Request) -> JSONResponse:
        payload = await _read_json(request)
        chats = payload.get("chats")
        if not isinstance(chats, list):
            raise ServiceError("chats 必须为数组。")
        return JSONResponse(await service.update_watched_chats(chats))

    async def backfill_start(request: Request) -> JSONResponse:
        payload = await _read_json(request)
        raw_limit = payload.get("limit")
        limit = None
        if raw_limit is not None:
            try:
                limit = max(1, min(500000, int(raw_limit)))
            except (TypeError, ValueError) as exc:
                raise ServiceError("limit 必须为正整数。") from exc
        chats = payload.get("chats")
        if chats is not None and not isinstance(chats, list):
            raise ServiceError("chats 必须为数组。")
        return JSONResponse(await service.start_backfill(limit=limit, chats=chats))

    async def backfill_stop(_request: Request) -> JSONResponse:
        return JSONResponse(await service.stop_backfill())

    # ------------------------------------------------------------------
    # Downloads & Bot
    # ------------------------------------------------------------------

    async def list_downloads(request: Request) -> JSONResponse:
        status = request.query_params.get("status") or None
        raw_chat_id = request.query_params.get("chat_id")
        chat_id = int(raw_chat_id) if raw_chat_id and raw_chat_id.lstrip("-").isdigit() else None
        search = request.query_params.get("search") or None
        limit = _query_int(request, "limit", 50, min_val=1, max_val=200)
        offset = _query_int(request, "offset", 0, min_val=0)
        return JSONResponse(
            service.store.list_downloads(
                status=status,
                chat_id=chat_id,
                search=search,
                limit=limit,
                offset=offset,
            )
        )

    async def list_download_chats(_request: Request) -> JSONResponse:
        return JSONResponse({"items": service.store.list_recorded_chats()})

    async def retry_all_failed(_request: Request) -> JSONResponse:
        return JSONResponse(await service.retry_all_failed())

    async def download_from_link(request: Request) -> JSONResponse:
        payload = await _read_json(request)
        return JSONResponse({"items": await service.download_from_links(str(payload.get("text") or ""))})

    async def bot_reconnect(_request: Request) -> JSONResponse:
        return JSONResponse(await service.reconnect_bot())

    async def bot_test_notify(_request: Request) -> JSONResponse:
        return JSONResponse(await service.send_test_bot_notification())

    async def retry_download(request: Request) -> JSONResponse:
        record_id = int(request.path_params["record_id"])
        return JSONResponse(await service.retry_download(record_id))

    async def delete_download(request: Request) -> JSONResponse:
        record_id = int(request.path_params["record_id"])
        delete_file = _query_bool(request, "delete_file", False)
        return JSONResponse(service.delete_download(record_id, delete_file=delete_file))

    async def serve_download_file(request: Request) -> FileResponse:
        record_id = int(request.path_params["record_id"])
        download = _query_bool(request, "download", False)
        path = service.resolve_download_file(record_id)
        media_type, _ = mimetypes.guess_type(path.name)
        if download:
            return FileResponse(
                path=path,
                media_type=media_type or "application/octet-stream",
                filename=path.name,
            )
        return FileResponse(path=path, media_type=media_type or "video/mp4")

    # ------------------------------------------------------------------
    # Config, Network & Xray
    # ------------------------------------------------------------------

    async def get_config(_request: Request) -> JSONResponse:
        return JSONResponse(service.get_config_for_api())

    async def put_config(request: Request) -> JSONResponse:
        payload = await _read_json(request)
        return JSONResponse(await service.update_config(payload))

    async def network_test_proxy(request: Request) -> JSONResponse:
        payload = await _read_json(request)
        proxy_url = payload.get("proxy_url")
        return JSONResponse(
            await service.test_proxy(str(proxy_url) if proxy_url is not None else None)
        )

    async def xray_status(_request: Request) -> JSONResponse:
        return JSONResponse(service.get_xray_status())

    async def xray_generate(request: Request) -> JSONResponse:
        payload = await _read_json(request)
        return JSONResponse(
            await service.generate_xray_config(
                vless_link=str(payload.get("vless_link") or ""),
                listen=str(payload.get("listen") or "0.0.0.0"),
                socks_port=int(payload.get("socks_port") or 10808),
                http_port=int(payload.get("http_port") or 10809),
                loglevel=str(payload.get("loglevel") or "warning"),
                apply_proxy_url=payload.get("apply_proxy_url") or None,
            )
        )

    # ------------------------------------------------------------------
    # Frontend Static Pages & Assets
    # ------------------------------------------------------------------

    async def index(_request: Request) -> HTMLResponse:
        return HTMLResponse(content=(STATIC_DIR / "index.html").read_text(encoding="utf-8"))

    async def miniapp_index(_request: Request) -> HTMLResponse:
        return HTMLResponse(content=(STATIC_DIR / "miniapp.html").read_text(encoding="utf-8"))

    async def favicon(_request: Request) -> Response:
        return Response(status_code=204)

    async def static_asset(request: Request) -> FileResponse:
        filename = request.path_params["filename"]
        target = (STATIC_DIR / filename).resolve()
        try:
            target.relative_to(STATIC_DIR.resolve())
        except ValueError as exc:
            raise HTTPException(status_code=404, detail="Not found") from exc
        if not target.is_file():
            raise HTTPException(status_code=404, detail="Not found")
        media_type, _ = mimetypes.guess_type(target.name)
        return FileResponse(path=target, media_type=media_type or "application/octet-stream")

    # ------------------------------------------------------------------
    # Error Handlers & Routes
    # ------------------------------------------------------------------

    async def handle_service_error(_request: Request, exc: ServiceError) -> JSONResponse:
        return JSONResponse(status_code=exc.status_code, content={"detail": str(exc)})

    async def handle_http_exception(_request: Request, exc: HTTPException) -> JSONResponse:
        return JSONResponse(status_code=exc.status_code, content={"detail": exc.detail})

    routes = [
        Route("/api/health", health, methods=["GET"]),
        Route("/api/auth/status", auth_status, methods=["GET"]),
        Route("/api/auth/login", auth_login, methods=["POST"]),
        Route("/api/miniapp/auth", miniapp_auth, methods=["POST"]),
        Route("/api/auth/logout", auth_logout, methods=["POST"]),
        Route("/api/overview", protected(overview), methods=["GET"]),
        Route("/api/logs", protected(logs), methods=["GET"]),
        Route("/api/events", protected(events_stream), methods=["GET"]),
        Route("/api/listener/start", protected(listener_start), methods=["POST"]),
        Route("/api/listener/stop", protected(listener_stop), methods=["POST"]),
        Route("/api/listener/reload", protected(listener_reload), methods=["POST"]),
        Route("/api/telegram/reconnect", protected(telegram_reconnect), methods=["POST"]),
        Route("/api/telegram/auth/send-code", protected(telegram_send_code), methods=["POST"]),
        Route("/api/telegram/auth/verify-code", protected(telegram_verify_code), methods=["POST"]),
        Route("/api/telegram/auth/verify-password", protected(telegram_verify_password), methods=["POST"]),
        Route("/api/telegram/auth/qr/start", protected(telegram_qr_start), methods=["POST"]),
        Route("/api/telegram/auth/qr/status", protected(telegram_qr_status), methods=["GET"]),
        Route("/api/telegram/auth/logout", protected(telegram_logout), methods=["POST"]),
        Route("/api/telegram/dialogs", protected(telegram_dialogs), methods=["GET"]),
        Route("/api/chats", protected(update_chats), methods=["PUT"]),
        Route("/api/backfill/start", protected(backfill_start), methods=["POST"]),
        Route("/api/backfill/stop", protected(backfill_stop), methods=["POST"]),
        Route("/api/downloads", protected(list_downloads), methods=["GET"]),
        Route("/api/downloads/chats", protected(list_download_chats), methods=["GET"]),
        Route("/api/downloads/retry-failed", protected(retry_all_failed), methods=["POST"]),
        Route("/api/downloads/from-link", protected(download_from_link), methods=["POST"]),
        Route("/api/downloads/{record_id:int}/retry", protected(retry_download), methods=["POST"]),
        Route("/api/downloads/{record_id:int}", protected(delete_download), methods=["DELETE"]),
        Route("/api/downloads/{record_id:int}/file", protected(serve_download_file), methods=["GET"]),
        Route("/api/bot/reconnect", protected(bot_reconnect), methods=["POST"]),
        Route("/api/bot/test-notify", protected(bot_test_notify), methods=["POST"]),
        Route("/api/config", protected(get_config), methods=["GET"]),
        Route("/api/config", protected(put_config), methods=["PUT"]),
        Route("/api/network/test-proxy", protected(network_test_proxy), methods=["POST"]),
        Route("/api/xray/status", protected(xray_status), methods=["GET"]),
        Route("/api/xray/generate", protected(xray_generate), methods=["POST"]),
        Route("/", index, methods=["GET"]),
        Route("/miniapp", miniapp_index, methods=["GET"]),
        Route("/favicon.ico", favicon, methods=["GET"]),
        Route("/assets/{filename:path}", static_asset, methods=["GET"]),
    ]

    app = Starlette(
        routes=routes,
        lifespan=lifespan,
        exception_handlers={
            ServiceError: handle_service_error,
            HTTPException: handle_http_exception,
        },
    )
    app.state.service = service
    return app
