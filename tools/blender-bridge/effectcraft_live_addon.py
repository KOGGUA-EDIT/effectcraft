"""EffectCraft Live Link add-on for Blender 4.x / 5.x.

Allows EffectCraft to render directly against an open, unsaved Blender GUI
session without touching port 9877:
- Linux / macOS: Unix Domain Socket (`/tmp/effectcraft-blender-live-<uid>.sock`).
- Windows: authenticated `127.0.0.1` loopback TCP discovered via
  `%TEMP%\\effectcraft-blender-live.json`.
- Override on any platform with `EFFECTCRAFT_BLENDER_SOCKET=tcp://127.0.0.1:<port>`.
"""

bl_info = {
    "name": "EffectCraft Unified 3D Live Link",
    "author": "EffectCraft",
    "version": (0, 2, 0),
    "blender": (4, 0, 0),
    "location": "View3D > Sidebar > EffectCraft",
    "description": "Unifies the active Blender 3D scene with EffectCraft without saving.",
    "category": "3D View",
}

import hmac
import ipaddress
import json
import os
import secrets
import socket
import sys
import tempfile
import traceback
import bpy

_HERE = os.path.dirname(os.path.abspath(__file__))
if _HERE not in sys.path:
    sys.path.insert(0, _HERE)

import ec_blender_core  # noqa: E402

_SERVER_SOCK: socket.socket | None = None
_ENDPOINT_LABEL = ""
_AUTH_TOKEN: str | None = None
_INFO_PATH: str | None = None
_SOCKET_PATH: str | None = None
_LAST_REVISION = 0


def _parse_tcp_override(raw: str) -> tuple[str, int] | None:
    if not raw.startswith("tcp://"):
        return None
    addr = raw[len("tcp://") :].strip()
    if addr.startswith("["):
        host, _, rest = addr[1:].partition("]")
        if not rest.startswith(":"):
            return None
        port_str = rest[1:]
    else:
        host, _, port_str = addr.rpartition(":")
    if not host or not port_str:
        return None
    ip = ipaddress.ip_address(host)
    if not ip.is_loopback:
        raise ValueError(f"Refusing non-loopback address: {raw}")
    port = int(port_str)
    if not (0 <= port <= 65535):
        raise ValueError(f"Invalid TCP port: {port}")
    return (host, port)


def _use_unix_socket() -> bool:
    custom = os.environ.get("EFFECTCRAFT_BLENDER_SOCKET", "").strip()
    if custom.startswith("tcp://"):
        return False
    return os.name != "nt" and hasattr(socket, "AF_UNIX") and hasattr(os, "getuid")


def _default_unix_socket_path() -> str:
    custom = os.environ.get("EFFECTCRAFT_BLENDER_SOCKET", "").strip()
    if custom:
        return custom
    return f"/tmp/effectcraft-blender-live-{os.getuid()}.sock"


def _default_info_path() -> str:
    return os.path.join(tempfile.gettempdir(), "effectcraft-blender-live.json")


def _on_depsgraph_update(_scene, _depsgraph):
    global _LAST_REVISION
    _LAST_REVISION += 1


def _poll_socket() -> float:
    if _SERVER_SOCK is None:
        return 0.1
    try:
        conn, _ = _SERVER_SOCK.accept()
    except BlockingIOError:
        return 0.03
    except OSError:
        return 0.1
    try:
        conn.settimeout(30.0)
        buf = b""
        while b"\n" not in buf:
            chunk = conn.recv(65536)
            if not chunk:
                break
            buf += chunk
        if buf:
            line = buf.split(b"\n", 1)[0].decode("utf-8")
            req = json.loads(line)
            if _AUTH_TOKEN is not None:
                supplied = req.pop("auth_token", "")
                if not isinstance(supplied, str) or not hmac.compare_digest(supplied, _AUTH_TOKEN):
                    conn.sendall(b'{"ok":false,"error":"unauthorized"}\n')
                    return 0.01
            res = ec_blender_core.handle_request(req, live_mode=True)
            res["revision"] = _LAST_REVISION
            conn.sendall((json.dumps(res, separators=(",", ":")) + "\n").encode("utf-8"))
    except Exception as exc:
        err = {"ok": False, "error": str(exc), "trace": traceback.format_exc()}
        try:
            conn.sendall((json.dumps(err, separators=(",", ":")) + "\n").encode("utf-8"))
        except OSError:
            pass
    finally:
        conn.close()
    return 0.01


def _start_server() -> None:
    global _SERVER_SOCK, _ENDPOINT_LABEL, _AUTH_TOKEN, _INFO_PATH, _SOCKET_PATH
    if _SERVER_SOCK is not None:
        return
    custom = os.environ.get("EFFECTCRAFT_BLENDER_SOCKET", "").strip()
    if _use_unix_socket():
        sock_path = _default_unix_socket_path()
        if os.path.exists(sock_path):
            try:
                os.unlink(sock_path)
            except OSError:
                pass
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.bind(sock_path)
        os.chmod(sock_path, 0o600)
        _AUTH_TOKEN = None
        _SOCKET_PATH = sock_path
        _INFO_PATH = None
        _ENDPOINT_LABEL = sock_path
    else:
        tcp_override = _parse_tcp_override(custom) if custom else None
        host, port = tcp_override if tcp_override is not None else ("127.0.0.1", 0)
        family = socket.AF_INET6 if ":" in host else socket.AF_INET
        sock = socket.socket(family, socket.SOCK_STREAM)
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        sock.bind((host, port))
        bound_host, bound_port = sock.getsockname()[:2]
        _SOCKET_PATH = None
        if tcp_override is None:
            _AUTH_TOKEN = secrets.token_hex(32)
            info_path = _default_info_path()
            with open(info_path, "w", encoding="utf-8") as fh:
                json.dump({"host": bound_host, "port": bound_port, "token": _AUTH_TOKEN}, fh)
            _INFO_PATH = info_path
        else:
            env_token = os.environ.get("EFFECTCRAFT_BLENDER_TOKEN", "").strip()
            _AUTH_TOKEN = env_token or None
            _INFO_PATH = None
        _ENDPOINT_LABEL = f"tcp://{bound_host}:{bound_port}"
    sock.listen(4)
    sock.setblocking(False)
    _SERVER_SOCK = sock
    if _on_depsgraph_update not in bpy.app.handlers.depsgraph_update_post:
        bpy.app.handlers.depsgraph_update_post.append(_on_depsgraph_update)
    if not bpy.app.timers.is_registered(_poll_socket):
        bpy.app.timers.register(_poll_socket, first_interval=0.05)


def _stop_server() -> None:
    global _SERVER_SOCK, _ENDPOINT_LABEL, _AUTH_TOKEN, _INFO_PATH, _SOCKET_PATH
    if bpy.app.timers.is_registered(_poll_socket):
        bpy.app.timers.unregister(_poll_socket)
    if _on_depsgraph_update in bpy.app.handlers.depsgraph_update_post:
        bpy.app.handlers.depsgraph_update_post.remove(_on_depsgraph_update)
    if _SERVER_SOCK is not None:
        _SERVER_SOCK.close()
        _SERVER_SOCK = None
    for path in (_SOCKET_PATH, _INFO_PATH):
        if path and os.path.exists(path):
            try:
                os.unlink(path)
            except OSError:
                pass
    _SOCKET_PATH = None
    _INFO_PATH = None
    _AUTH_TOKEN = None
    _ENDPOINT_LABEL = ""


class EC_OT_toggle_live(bpy.types.Operator):
    bl_idname = "effectcraft.toggle_live_link"
    bl_label = "Toggle EffectCraft Live Link"

    def execute(self, context):
        if _SERVER_SOCK is None:
            _start_server()
            self.report({"INFO"}, f"EffectCraft Live Link listening on {_ENDPOINT_LABEL}")
        else:
            _stop_server()
            self.report({"INFO"}, "EffectCraft Live Link stopped")
        return {"FINISHED"}


class EC_PT_live_panel(bpy.types.Panel):
    bl_label = "EffectCraft Live Link"
    bl_idname = "EC_PT_live_panel"
    bl_space_type = "VIEW_3D"
    bl_region_type = "UI"
    bl_category = "EffectCraft"

    def draw(self, context):
        layout = self.layout
        active = _SERVER_SOCK is not None
        layout.label(text="Status: Listening" if active else "Status: Stopped")
        if active and _ENDPOINT_LABEL:
            layout.label(text=_ENDPOINT_LABEL)
        layout.label(text=f"Revision: {_LAST_REVISION}")
        layout.operator(
            "effectcraft.toggle_live_link",
            text="Stop Live Link" if active else "Start Live Link",
        )


def register():
    bpy.utils.register_class(EC_OT_toggle_live)
    bpy.utils.register_class(EC_PT_live_panel)
    _start_server()


def unregister():
    _stop_server()
    bpy.utils.unregister_class(EC_PT_live_panel)
    bpy.utils.unregister_class(EC_OT_toggle_live)


if __name__ == "__main__":
    register()
