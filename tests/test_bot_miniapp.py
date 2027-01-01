from __future__ import annotations

import hashlib
import hmac
import json
import time
from dataclasses import replace
from pathlib import Path
from unittest.mock import AsyncMock, MagicMock
from urllib.parse import urlencode

import pytest
from starlette.testclient import TestClient
from telethon import TelegramClient

from tg_nas_downloader.bot import make_webview_button, parse_telegram_message_links
from tg_nas_downloader.web import DownloaderService, create_app
from tg_nas_downloader.web.auth import MiniAppAuthError, verify_telegram_init_data


def _sign_init_data(bot_token: str, user: dict, *, auth_date: int | None = None) -> str:
    params = {
        "auth_date": str(auth_date if auth_date is not None else int(time.time())),
        "query_id": "AAHdF6IQAAAAAN0XohDhrOrc",
        "user": json.dumps(user, separators=(",", ":")),
    }
    check_str = "\n".join(f"{k}={params[k]}" for k in sorted(params.keys()))
    secret = hmac.new(b"WebAppData", bot_token.encode("utf-8"), hashlib.sha256).digest()
    sig = hmac.new(secret, check_str.encode("utf-8"), hashlib.sha256).hexdigest()
    params["hash"] = sig
    return urlencode(params)


def _make_service(
    tmp_path: Path,
    *,
    password: str | None = None,
    bot_token: str = "123456:TEST_BOT_TOKEN_SECRET",
    allowed_users: list[int] | None = None,
    miniapp_url: str = "https://nas.example.com",
) -> DownloaderService:
    cfg_path = tmp_path / "data" / "config.yaml"
    cfg_path.parent.mkdir(parents=True, exist_ok=True)
    dest = tmp_path / "downloads"
    dest.mkdir(parents=True, exist_ok=True)
    users_yaml = "\n".join(f"    - {u}" for u in (allowed_users or []))
    users_block = f"\n{users_yaml}" if users_yaml else " []"
    pwd_line = f'  password: "{password}"\n' if password else '  password: ""\n'

    cfg_path.write_text(
        f"""telegram:
  api_id: ""
  api_hash: ""
  session: "{tmp_path / 'data' / 'telegram.session'}"
network:
  proxy_url: ""
  proxy_rdns: true
download:
  destination: "{dest}"
  tmp_dir: "{tmp_path / 'data' / 'tmp'}"
  chats: []
  history_limit: 50
  scan_on_start: false
  workers: 2
state:
  db: "{tmp_path / 'data' / 'state.sqlite3'}"
logging:
  level: INFO
web:
  host: "127.0.0.1"
  port: 8080
{pwd_line}  auto_start_listener: false
  xray_config_path: "{tmp_path / 'data' / 'xray-config.json'}"
bot:
  enabled: false
  token: "{bot_token}"
  session: "{tmp_path / 'data' / 'bot.session'}"
  allowed_user_ids:{users_block}
  miniapp_url: "{miniapp_url}"
""",
        encoding="utf-8",
    )
    return DownloaderService(cfg_path, auto_start_listener=False)


def test_parse_telegram_message_links() -> None:
    text = """
    Check out https://t.me/demo_channel/1234 and https://t.me/demo_channel/1234?single
    Topic link: https://t.me/demo_group/55/9988
    Private channel: https://t.me/c/1987654321/42
    Private topic: https://t.me/c/1987654321/10/43
    Ignored invite: https://t.me/joinchat/abcdef
    """
    refs = parse_telegram_message_links(text)
    assert [(r.peer, r.message_id) for r in refs] == [
        ("@demo_channel", 1234),
        ("@demo_group", 9988),
        (-1001987654321, 42),
        (-1001987654321, 43),
    ]


def test_make_webview_button_builds_markup() -> None:
    btn = make_webview_button("打开 Mini App", "https://nas.example.com/miniapp")
    markup = TelegramClient.build_reply_markup([[btn]])
    assert markup is not None


def test_verify_telegram_init_data_validation() -> None:
    token = "999999:ABC_SECRET_TOKEN"
    user = {"id": 424242, "first_name": "Gavin", "username": "gavin"}
    valid = _sign_init_data(token, user)
    parsed = verify_telegram_init_data(valid, token)
    assert parsed["user_id"] == 424242
    assert parsed["user"]["username"] == "gavin"

    # Wrong token fails
    with pytest.raises(MiniAppAuthError):
        verify_telegram_init_data(valid, "999999:WRONG_TOKEN")

    # Tampered data fails
    with pytest.raises(MiniAppAuthError):
        verify_telegram_init_data(valid.replace("424242", "111111"), token)

    # Expired auth_date fails
    expired = _sign_init_data(token, user, auth_date=int(time.time()) - 100000)
    with pytest.raises(MiniAppAuthError):
        verify_telegram_init_data(expired, token)


def test_miniapp_auth_and_smart_whitelist(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("WEBUI_PASSWORD", raising=False)
    monkeypatch.delenv("TELEGRAM_BOT_TOKEN", raising=False)
    bot_token = "123456:MINIAPP_TEST_TOKEN"

    # Password-protected WebUI + empty allowed_user_ids (smart whitelist falls back to service.me.id)
    service = _make_service(tmp_path, password="strong-password", bot_token=bot_token, allowed_users=[])
    assert service.config.bot.resolved_miniapp_url == "https://nas.example.com/miniapp"

    # Simulate logged-in owner account
    service.me = {"id": 777001, "display_name": "Owner", "username": "owner_tg", "phone_masked": "+86****000"}
    assert service.effective_allowed_user_ids() == {777001}

    monkeypatch.setattr(service, "_initial_connect", AsyncMock())
    monkeypatch.setattr(service, "_initial_start_bot", AsyncMock())

    app = create_app(service)
    with TestClient(app) as client:
        # Mini App static routes work
        assert client.get("/miniapp").status_code == 200
        assert client.get("/assets/miniapp.css").status_code == 200
        assert client.get("/assets/miniapp.js").status_code == 200

        # Protected API fails without auth
        assert client.get("/api/overview").status_code == 401

        # Stranger with valid Telegram signature is rejected (403)
        stranger_init = _sign_init_data(bot_token, {"id": 888999, "first_name": "Stranger"})
        r_denied = client.post("/api/miniapp/auth", json={"init_data": stranger_init})
        assert r_denied.status_code == 403

        # Owner with valid Telegram signature logs in automatically without WebUI password
        owner_init = _sign_init_data(bot_token, {"id": 777001, "first_name": "Owner", "username": "owner_tg"})
        r_ok = client.post("/api/miniapp/auth", json={"init_data": owner_init})
        assert r_ok.status_code == 200
        token = r_ok.json()["token"]
        assert token

        # Cookie AND X-Auth-Token both work
        assert client.get("/api/overview").status_code == 200
        client.cookies.clear()
        assert client.get("/api/overview", headers={"X-Auth-Token": token}).status_code == 200
        assert client.get(f"/api/overview?auth_token={token}").status_code == 200


def test_bot_config_update_and_link_download_endpoint(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("WEBUI_PASSWORD", raising=False)
    monkeypatch.delenv("TELEGRAM_BOT_TOKEN", raising=False)
    service = _make_service(tmp_path, allowed_users=[10001])

    monkeypatch.setattr(service, "_initial_connect", AsyncMock())
    monkeypatch.setattr(service, "_initial_start_bot", AsyncMock())
    monkeypatch.setattr(service.bot, "start", AsyncMock(return_value=service.bot.status_dict()))

    # Mock authorized personal client + downloader for link download test
    fake_msg = MagicMock()
    fake_client = MagicMock()
    fake_client.get_messages = AsyncMock(return_value=fake_msg)
    fake_client.disconnect = AsyncMock()
    fake_dl = MagicMock()
    fake_dl.is_video_message.return_value = True
    fake_dl.download_message = AsyncMock(return_value="done")
    fake_dl.active_downloads_snapshot.return_value = []
    fake_dl.stop_listening = MagicMock()
    fake_dl.wait_for_background_tasks = AsyncMock()

    service.client = fake_client
    service.downloader = fake_dl
    service.connection_state = "authorized"

    app = create_app(service)
    with TestClient(app) as client:
        # Update bot config via API
        upd = client.put(
            "/api/config",
            json={
                "bot": {
                    "enabled": True,
                    "allowed_user_ids": "10001, 20002",
                    "miniapp_url": "https://tgnas.example.com/miniapp",
                    "notify_on_complete": False,
                }
            },
        )
        assert upd.status_code == 200
        bot_cfg = upd.json()["config"]["bot"]
        assert bot_cfg["enabled"] is True
        assert bot_cfg["allowed_user_ids"] == [10001, 20002]
        assert bot_cfg["notify_on_complete"] is False

        # Download from Telegram link
        dl_res = client.post(
            "/api/downloads/from-link",
            json={"text": "https://t.me/c/1234567890/77"},
        )
        assert dl_res.status_code == 200
        items = dl_res.json()["items"]
        assert len(items) == 1
        assert items[0]["outcome"] == "done"
        fake_client.get_messages.assert_awaited_once_with(-1001234567890, ids=77)
