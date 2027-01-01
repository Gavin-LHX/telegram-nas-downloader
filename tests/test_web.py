from __future__ import annotations

from pathlib import Path
from unittest.mock import AsyncMock, MagicMock

import pytest
from starlette.testclient import TestClient

from tg_nas_downloader.config import ConfigError, load_config
from tg_nas_downloader.db import StateStore
from tg_nas_downloader.web import DownloaderService, create_app


def _make_service(tmp_path: Path, *, password: str | None = None) -> DownloaderService:
    cfg_path = tmp_path / "data" / "config.yaml"
    cfg_path.parent.mkdir(parents=True, exist_ok=True)
    dest = tmp_path / "downloads"
    dest.mkdir(parents=True, exist_ok=True)
    db_path = tmp_path / "data" / "state.sqlite3"
    xray_path = tmp_path / "data" / "xray-config.json"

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
  db: "{db_path}"
logging:
  level: INFO
web:
  host: "127.0.0.1"
  port: 8080
{pwd_line}  auto_start_listener: false
  xray_config_path: "{xray_path}"
""",
        encoding="utf-8",
    )
    return DownloaderService(cfg_path, auto_start_listener=False)


def test_config_strict_vs_incomplete(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("TELEGRAM_API_ID", raising=False)
    monkeypatch.delenv("TELEGRAM_API_HASH", raising=False)
    missing = tmp_path / "nonexistent.yaml"
    with pytest.raises(ConfigError):
        load_config(missing, allow_incomplete=False)

    cfg = load_config(missing, allow_incomplete=True)
    assert not cfg.has_telegram_credentials
    assert cfg.download.chats == []
    assert cfg.web.port == 8080


def test_state_store_stats_queries_and_stale_recovery(tmp_path: Path) -> None:
    dest = tmp_path / "downloads"
    dest.mkdir()
    sample_file = dest / "clip.mp4"
    sample_file.write_bytes(b"0" * 1024)

    store = StateStore(tmp_path / "state.sqlite3")
    store.mark_started(
        chat_id=-1001,
        message_id=1,
        media_key="doc:1",
        chat_title="Alpha",
        file_path=dest / "interrupted.mp4",
        size=2048,
    )
    recovered = store.mark_stale_downloading_failed()
    assert recovered == 1

    store.mark_done(
        chat_id=-1001,
        message_id=2,
        media_key="doc:2",
        chat_title="Alpha",
        file_path=sample_file,
        size=1024,
    )
    store.mark_skipped(
        chat_id=-1002,
        message_id=3,
        media_key="doc:3",
        chat_title="Beta",
        reason="too small",
        size=10,
    )

    stats = store.get_stats()
    assert stats["counts"]["done"] == 1
    assert stats["counts"]["failed"] == 1
    assert stats["counts"]["skipped"] == 1
    assert stats["total_done_bytes"] == 1024
    assert len(stats["by_chat"]) == 2

    listing = store.list_downloads(status="done", search="clip")
    assert listing["total"] == 1
    assert listing["items"][0]["file_exists"] is True

    deleted = store.delete_download(listing["items"][0]["id"])
    assert deleted is not None
    assert store.list_downloads()["total"] == 2
    store.close()


def test_webui_open_mode_and_endpoints(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("WEBUI_PASSWORD", raising=False)
    service = _make_service(tmp_path)
    sample_video = service.config.download.destination / "channel_a" / "demo.mp4"
    sample_video.parent.mkdir(parents=True, exist_ok=True)
    sample_video.write_bytes(b"\x00\x00\x00\x18ftypmp42" + b"x" * 200)

    service.store.mark_done(
        chat_id=-10099,
        message_id=42,
        media_key="document:42",
        chat_title="Demo Channel",
        file_path=sample_video,
        size=sample_video.stat().st_size,
    )
    service.store.mark_failed(
        chat_id=-10099,
        message_id=43,
        media_key="document:43",
        chat_title="Demo Channel",
        file_path=None,
        size=500,
        error="Network timeout",
    )

    app = create_app(service)
    with TestClient(app) as client:
        # HTML & static assets
        assert client.get("/").status_code == 200
        assert client.get("/assets/app.css").status_code == 200
        assert client.get("/assets/app.js").status_code == 200
        assert client.get("/assets/../app.py").status_code == 404

        # Auth open
        auth = client.get("/api/auth/status").json()
        assert auth["auth_enabled"] is False
        assert auth["authenticated"] is True

        # Overview & stats
        ov = client.get("/api/overview").json()
        assert ov["status"]["connection_state"] == "unconfigured"
        assert ov["stats"]["counts"]["done"] == 1
        assert ov["stats"]["counts"]["failed"] == 1

        # Downloads listing & file streaming
        dls = client.get("/api/downloads?status=done").json()
        assert dls["total"] == 1
        rec_id = dls["items"][0]["id"]
        file_resp = client.get(f"/api/downloads/{rec_id}/file")
        assert file_resp.status_code == 200
        assert file_resp.content.startswith(b"\x00\x00\x00\x18ftypmp42")

        # Watched chats update
        res = client.put("/api/chats", json={"chats": ["@test_channel", "-100123456"]})
        assert res.status_code == 200
        assert res.json()["configured_chats"] == ["@test_channel", -100123456]

        # Config update & layout validation
        bad_layout = client.put("/api/config", json={"download": {"layout": "../escape/{filename}"}})
        assert bad_layout.status_code == 400

        good_cfg = client.put(
            "/api/config",
            json={"download": {"workers": 4, "layout": "{chat_title}/{message_id}_{filename}"}},
        )
        assert good_cfg.status_code == 200
        assert good_cfg.json()["config"]["download"]["workers"] == 4

        # Xray generator
        xray_resp = client.post(
            "/api/xray/generate",
            json={
                "vless_link": "vless://11111111-2222-3333-4444-555555555555@example.com:443?encryption=none&security=tls&type=ws&path=%2Fws#test",
                "socks_port": 10808,
                "http_port": 10809,
                "apply_proxy_url": "socks5://xray:10808",
            },
        )
        assert xray_resp.status_code == 200
        xray_data = xray_resp.json()["xray"]
        assert xray_data["exists"] is True
        assert xray_data["address"] == "example.com"
        assert xray_data["security"] == "tls"

        # Delete record & local file
        del_resp = client.delete(f"/api/downloads/{rec_id}?delete_file=true")
        assert del_resp.status_code == 200
        assert del_resp.json()["file_deleted"] is True
        assert not sample_video.exists()


def test_webui_optional_password_auth(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("WEBUI_PASSWORD", raising=False)
    service = _make_service(tmp_path, password="secret-nas-password")
    app = create_app(service)

    with TestClient(app) as client:
        assert client.get("/api/health").status_code == 200
        status = client.get("/api/auth/status").json()
        assert status["auth_enabled"] is True
        assert status["authenticated"] is False

        # Protected API blocked
        assert client.get("/api/overview").status_code == 401
        assert client.get("/api/config").status_code == 401

        # Wrong password rejected
        assert client.post("/api/auth/login", json={"password": "wrong"}).status_code == 401

        # Correct password sets HttpOnly cookie
        login_resp = client.post("/api/auth/login", json={"password": "secret-nas-password"})
        assert login_resp.status_code == 200
        assert client.get("/api/auth/status").json()["authenticated"] is True
        assert client.get("/api/overview").status_code == 200

        # Logout revokes cookie
        client.post("/api/auth/logout")
        assert client.get("/api/overview").status_code == 401


def test_telegram_qr_svg_and_login_flow_mocked(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("WEBUI_PASSWORD", raising=False)
    service = _make_service(tmp_path)

    fake_user = MagicMock(id=987654, first_name="Gavin", last_name="", username="gavin_test", phone="8613800138000")
    fake_client = MagicMock()
    fake_client.is_connected.return_value = True
    fake_client.is_user_authorized = AsyncMock(return_value=False)
    fake_client.send_code_request = AsyncMock(
        return_value=MagicMock(phone_code_hash="hash123", type=MagicMock())
    )
    fake_client.sign_in = AsyncMock(return_value=fake_user)
    fake_client.get_me = AsyncMock(return_value=fake_user)
    fake_client.disconnect = AsyncMock()
    service.client = fake_client
    service.config = load_config(service.config_path, allow_incomplete=True)

    # Inject valid credentials in-memory for login test
    from dataclasses import replace

    service.config = replace(
        service.config,
        telegram=replace(service.config.telegram, api_id=123456, api_hash="0123456789abcdef0123456789abcdef"),
    )
    service.connection_state = "unauthorized"

    svg = service._render_qr_svg("tg://login?token=example")
    assert "<svg" in svg and "</svg>" in svg

    app = create_app(service)
    # Prevent startup background task from replacing our mocked client
    monkeypatch.setattr(service, "_initial_connect", AsyncMock())

    with TestClient(app) as client:
        r1 = client.post("/api/telegram/auth/send-code", json={"phone": "+8613800138000"})
        assert r1.status_code == 200
        assert r1.json()["status"] == "code_sent"

        r2 = client.post("/api/telegram/auth/verify-code", json={"code": "12345"})
        assert r2.status_code == 200
        assert r2.json()["status"] == "authorized"
        assert r2.json()["me"]["username"] == "gavin_test"
