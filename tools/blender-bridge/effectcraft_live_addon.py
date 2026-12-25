"""EffectCraft Live Link add-on for Blender 4.x / 5.x.

Allows EffectCraft to render directly against an open, unsaved Blender GUI
session over a dedicated Unix Domain Socket (never touching port 9877).
"""

bl_info = {
    "name": "EffectCraft Unified 3D Live Link",
    "author": "EffectCraft",
    "version": (0, 1, 0),
    "blender": (4, 0, 0),
    "location": "View3D > Sidebar > EffectCraft",
    "description": "Unifies the active Blender 3D scene with EffectCraft without saving.",
    "category": "3D View",
}

import json
import os
import socket
import sys
import traceback
import bpy

_HERE = os.path.dirname(os.path.abspath(__file__))
if _HERE not in sys.path:
    sys.path.insert(0, _HERE)

import ec_blender_core  # noqa: E402

_SERVER_SOCK: socket.socket | None = None
_SOCKET_PATH = os.environ.get(
    "EFFECTCRAFT_BLENDER_SOCKET",
    f"/tmp/effectcraft-blender-live-{os.getuid()}.sock",
)
_LAST_REVISION = 0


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
    global _SERVER_SOCK
    if _SERVER_SOCK is not None:
        return
    if os.path.exists(_SOCKET_PATH):
        try:
            os.unlink(_SOCKET_PATH)
        except OSError:
            pass
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.bind(_SOCKET_PATH)
    os.chmod(_SOCKET_PATH, 0o600)
    sock.listen(4)
    sock.setblocking(False)
    _SERVER_SOCK = sock
    if _on_depsgraph_update not in bpy.app.handlers.depsgraph_update_post:
        bpy.app.handlers.depsgraph_update_post.append(_on_depsgraph_update)
    if not bpy.app.timers.is_registered(_poll_socket):
        bpy.app.timers.register(_poll_socket, first_interval=0.05)


def _stop_server() -> None:
    global _SERVER_SOCK
    if bpy.app.timers.is_registered(_poll_socket):
        bpy.app.timers.unregister(_poll_socket)
    if _on_depsgraph_update in bpy.app.handlers.depsgraph_update_post:
        bpy.app.handlers.depsgraph_update_post.remove(_on_depsgraph_update)
    if _SERVER_SOCK is not None:
        _SERVER_SOCK.close()
        _SERVER_SOCK = None
    if os.path.exists(_SOCKET_PATH):
        try:
            os.unlink(_SOCKET_PATH)
        except OSError:
            pass


class EC_OT_toggle_live(bpy.types.Operator):
    bl_idname = "effectcraft.toggle_live_link"
    bl_label = "Toggle EffectCraft Live Link"

    def execute(self, context):
        if _SERVER_SOCK is None:
            _start_server()
            self.report({"INFO"}, f"EffectCraft Live Link listening on {_SOCKET_PATH}")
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
