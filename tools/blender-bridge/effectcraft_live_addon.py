"""EffectCraft Live Link add-on for Blender 4.x / 5.x.

Allows EffectCraft to render and sync transforms directly against an open,
unsaved Blender GUI session without touching port 9877:
- Linux / macOS: Unix Domain Socket (`/tmp/effectcraft-blender-live-<uid>.sock`).
- Windows: authenticated `127.0.0.1` loopback TCP discovered via
  `%TEMP%\\effectcraft-blender-live.json` (override path with
  `EFFECTCRAFT_BLENDER_LIVE_INFO`).
- Override on any platform with `EFFECTCRAFT_BLENDER_SOCKET` (Unix socket path
  or `tcp://127.0.0.1:<port>`).
"""

bl_info = {
    "name": "EffectCraft Unified 3D Live Link",
    "author": "EffectCraft",
    "version": (0, 4, 0),
    "blender": (4, 0, 0),
    "location": "View3D > Sidebar > EffectCraft",
    "description": "Unifies the active Blender 3D scene with EffectCraft without saving.",
    "category": "3D View",
}

import atexit
import hmac
import ipaddress
import json
import os
import secrets
import socket
import sys
import tempfile
import time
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
_DIRTY_AT: float | None = None
_DEBOUNCE_SEC = 0.5

_POST_REQUEST_SUPPRESS_SEC = 0.35
_SUPPRESS_UNTIL: float = 0.0

_SNAPSHOT_SEQ = 0
_SNAPSHOT_PATH: str | None = None
_SNAPSHOT_HISTORY: list[str] = []
_SNAPSHOT_PENDING_INITIAL = False

_TRANSFORM_REV = 0
_TRANSFORM_DIRTY_AT: float | None = None
_TRANSFORM_DEBOUNCE_SEC = 0.05
_LATEST_USER_MATRIX_BL: list[list[float]] | None = None
_LAST_SEEN_USER_MATRIX_BL: list[list[float]] | None = None

_LAST_ACTION_FP: int | None = None
_LAST_ACTION_CHECK_AT: float = 0.0
_ACTION_CHECK_INTERVAL_SEC = 0.5


def _iter_action_fcurves(action):
    fcs = getattr(action, "fcurves", None)
    if fcs is not None:
        for fc in fcs:
            yield fc
        return
    # Blender 5.x layered actions: action -> layers -> strips -> channelbags -> fcurves.
    for layer in getattr(action, "layers", []) or []:
        for strip in getattr(layer, "strips", []) or []:
            for bag in getattr(strip, "channelbags", []) or []:
                for fc in getattr(bag, "fcurves", []) or []:
                    yield fc


def _action_keyframe_fingerprint() -> int:
    entries: list[tuple] = []
    for action in bpy.data.actions:
        for fc in _iter_action_fcurves(action):
            kps = getattr(fc, "keyframe_points", None) or []
            sx = 0.0
            sy = 0.0
            for kp in kps:
                co = kp.co
                sx += float(co[0])
                sy += float(co[1])
            entries.append((action.name, fc.data_path, int(fc.array_index), len(kps), round(sx, 4), round(sy, 4)))
    entries.sort()
    return hash(tuple(entries))


def _shm_dir() -> str:
    if os.name != "nt" and os.path.isdir("/dev/shm") and os.access("/dev/shm", os.W_OK):
        return "/dev/shm"
    return tempfile.gettempdir()


def _arm_suppress_window() -> None:
    global _SUPPRESS_UNTIL
    _SUPPRESS_UNTIL = time.monotonic() + _POST_REQUEST_SUPPRESS_SEC


def _cleanup_old_snapshots(keep_latest: bool) -> None:
    global _SNAPSHOT_PATH, _SNAPSHOT_HISTORY
    keep = _SNAPSHOT_PATH if keep_latest else None
    remaining: list[str] = []
    for path in _SNAPSHOT_HISTORY:
        if keep is not None and path == keep:
            remaining.append(path)
            continue
        try:
            if os.path.exists(path):
                os.unlink(path)
        except OSError:
            pass
    _SNAPSHOT_HISTORY = remaining
    if not keep_latest:
        _SNAPSHOT_PATH = None


atexit.register(lambda: _cleanup_old_snapshots(keep_latest=False))


def _export_snapshot() -> str | None:
    global _SNAPSHOT_SEQ, _SNAPSHOT_PATH
    _SNAPSHOT_SEQ += 1
    snap_path = os.path.join(_shm_dir(), f"ec_bl_snap_{os.getpid()}_r{_SNAPSHOT_SEQ}.blend")
    prev_in_req = ec_blender_core._IN_EC_REQUEST
    ec_blender_core._IN_EC_REQUEST = True
    try:
        res = bpy.ops.wm.save_as_mainfile(
            filepath=snap_path,
            copy=True,
            compress=False,
            relative_remap=True,
        )
        if res == {"FINISHED"} and os.path.isfile(snap_path):
            _SNAPSHOT_PATH = snap_path
            _SNAPSHOT_HISTORY.append(snap_path)
            _cleanup_old_snapshots(keep_latest=True)
            return snap_path
    except Exception:
        try:
            if os.path.exists(snap_path):
                os.unlink(snap_path)
        except OSError:
            pass
        return None
    finally:
        ec_blender_core._IN_EC_REQUEST = prev_in_req
        _arm_suppress_window()
    try:
        if os.path.exists(snap_path):
            os.unlink(snap_path)
    except OSError:
        pass
    return None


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
    custom = os.environ.get("EFFECTCRAFT_BLENDER_LIVE_INFO", "").strip()
    if custom:
        return custom
    return os.path.join(tempfile.gettempdir(), "effectcraft-blender-live.json")


def _on_depsgraph_update(_scene, _depsgraph):
    global _DIRTY_AT, _TRANSFORM_DIRTY_AT, _LATEST_USER_MATRIX_BL, _LAST_SEEN_USER_MATRIX_BL
    now = time.monotonic()
    if ec_blender_core._IN_EC_REQUEST or now < _SUPPRESS_UNTIL:
        return
    _DIRTY_AT = now
    target_name, mat = ec_blender_core.get_tracked_transform()
    if target_name and mat is not None:
        if ec_blender_core.matrix_max_diff(mat, ec_blender_core._LAST_EC_PUSHED_MATRIX) > 1e-4:
            if ec_blender_core.matrix_max_diff(mat, _LAST_SEEN_USER_MATRIX_BL) > 1e-4:
                _LAST_SEEN_USER_MATRIX_BL = mat
                _LATEST_USER_MATRIX_BL = mat
                _TRANSFORM_DIRTY_AT = now


def _flush_debounced_events() -> None:
    global _LAST_REVISION, _DIRTY_AT, _TRANSFORM_REV, _TRANSFORM_DIRTY_AT, _SNAPSHOT_PENDING_INITIAL
    now = time.monotonic()
    if _SNAPSHOT_PENDING_INITIAL and _DIRTY_AT is None:
        _SNAPSHOT_PENDING_INITIAL = False
        if bpy.data.is_dirty or not bpy.data.filepath:
            if _export_snapshot() is not None:
                _LAST_REVISION += 1
    if _DIRTY_AT is not None and (now - _DIRTY_AT) >= _DEBOUNCE_SEC:
        if _export_snapshot() is not None:
            _LAST_REVISION += 1
            _DIRTY_AT = None
        else:
            # Transient failure (e.g. modal drag): retry after another debounce window.
            _DIRTY_AT = now
    if _TRANSFORM_DIRTY_AT is not None and (now - _TRANSFORM_DIRTY_AT) >= _TRANSFORM_DEBOUNCE_SEC:
        _TRANSFORM_REV += 1
        _TRANSFORM_DIRTY_AT = None


def _poll_socket() -> float:
    global _LAST_ACTION_FP, _LAST_ACTION_CHECK_AT, _DIRTY_AT
    _flush_debounced_events()
    now = time.monotonic()
    if (
        not ec_blender_core._IN_EC_REQUEST
        and now >= _SUPPRESS_UNTIL
        and (now - _LAST_ACTION_CHECK_AT) >= _ACTION_CHECK_INTERVAL_SEC
    ):
        _LAST_ACTION_CHECK_AT = now
        try:
            fp = _action_keyframe_fingerprint()
            if _LAST_ACTION_FP is not None and fp != _LAST_ACTION_FP:
                _DIRTY_AT = now
            _LAST_ACTION_FP = fp
        except Exception:
            pass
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
            op = req.get("op")
            if op == "export_snapshot":
                snap = _export_snapshot()
                res = {"ok": snap is not None, "snapshot_path": snap, "live": True}
            else:
                res = ec_blender_core.handle_request(req, live_mode=True)
                if op not in ("ping", "status", "inspect_props", "inspect_controls", "shutdown"):
                    _arm_suppress_window()
            res["revision"] = _LAST_REVISION
            res["transform_rev"] = _TRANSFORM_REV
            res["snapshot_path"] = _SNAPSHOT_PATH
            if op == "status" and _LATEST_USER_MATRIX_BL is not None:
                res["transform_matrix_bl"] = _LATEST_USER_MATRIX_BL
            elif op == "sync_transform":
                _clear_pending_user_transform()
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


def _clear_pending_user_transform() -> None:
    global _LATEST_USER_MATRIX_BL, _LAST_SEEN_USER_MATRIX_BL, _TRANSFORM_DIRTY_AT
    _LATEST_USER_MATRIX_BL = None
    _LAST_SEEN_USER_MATRIX_BL = ec_blender_core._LAST_EC_PUSHED_MATRIX
    _TRANSFORM_DIRTY_AT = None


def _start_server() -> None:
    global _SERVER_SOCK, _ENDPOINT_LABEL, _AUTH_TOKEN, _INFO_PATH, _SOCKET_PATH, _SNAPSHOT_PENDING_INITIAL
    if _SERVER_SOCK is not None:
        return
    custom = os.environ.get("EFFECTCRAFT_BLENDER_SOCKET", "").strip()
    if _use_unix_socket():
        sock_path = _default_unix_socket_path()
        tmp_sock = f"{sock_path}.tmp.{os.getpid()}"
        if os.path.exists(tmp_sock):
            try:
                os.unlink(tmp_sock)
            except OSError:
                pass
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            sock.bind(tmp_sock)
            os.chmod(tmp_sock, 0o600)
            sock.listen(4)
            os.replace(tmp_sock, sock_path)
        except OSError:
            sock.close()
            try:
                if os.path.exists(tmp_sock):
                    os.unlink(tmp_sock)
            except OSError:
                pass
            raise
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
    _SNAPSHOT_PENDING_INITIAL = True
    if _on_depsgraph_update not in bpy.app.handlers.depsgraph_update_post:
        bpy.app.handlers.depsgraph_update_post.append(_on_depsgraph_update)
    if not bpy.app.timers.is_registered(_poll_socket):
        bpy.app.timers.register(_poll_socket, first_interval=0.05)


def _stop_server() -> None:
    global _SERVER_SOCK, _ENDPOINT_LABEL, _AUTH_TOKEN, _INFO_PATH, _SOCKET_PATH
    global _DIRTY_AT, _TRANSFORM_DIRTY_AT, _SNAPSHOT_PENDING_INITIAL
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
    _cleanup_old_snapshots(keep_latest=False)
    _DIRTY_AT = None
    _TRANSFORM_DIRTY_AT = None
    _SNAPSHOT_PENDING_INITIAL = False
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
        target_name, _ = ec_blender_core.get_tracked_transform()
        if target_name:
            layout.label(text=f"Target: {target_name}")
        layout.label(text=f"Revision: {_LAST_REVISION} (T:{_TRANSFORM_REV})")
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
