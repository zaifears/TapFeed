"""
TapFeed camera helper (pytapo).

Runs pytapo for the Rust app and nothing else. One JSON object per line:

    stdin   {"id": 1, "cmd": "connect", "host": "...", ...}
    stdout  {"id": 1, "ok": true, "result": {...}}
            {"id": 1, "ok": false, "code": "ERR_CLOUD_AUTH", "message": "..."}
            {"event": "download_progress", "id": 4, "progress": 120, "total": 300}

stdout carries only protocol lines; anything pytapo prints goes to stderr.
Passwords arrive over stdin only and are never written anywhere.
"""

from __future__ import annotations

import asyncio
import base64
import datetime
import json
import logging
import os
import re
import sys
import threading
import time
import traceback
from typing import Any, Callable, Dict, List, Optional

# Keep the protocol channel clean before importing pytapo.
_PROTOCOL_OUT = sys.__stdout__
sys.stdout = sys.stderr
for stream in (sys.stdin, _PROTOCOL_OUT, sys.stderr):
    try:
        stream.reconfigure(encoding="utf-8")
    except Exception:
        pass

from pytapo import Tapo  # noqa: E402
from pytapo.media_stream._utils import StreamType  # noqa: E402
from pytapo.media_stream.talk import Talk  # noqa: E402

# pytapo logs speaker setup and failures (how long it took, which step stopped) at
# debug level: send those to stderr, which the app writes to its log.
_talk_log = logging.getLogger("pytapo.media_stream.talk")
_talk_log_handler = logging.StreamHandler(sys.stderr)
_talk_log_handler.setFormatter(logging.Formatter("two-way audio: %(message)s"))
_talk_log.addHandler(_talk_log_handler)
_talk_log.setLevel(logging.DEBUG)
_talk_log.propagate = False
from pytapo.version import PYTAPO_VERSION  # noqa: E402

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from tswriter import TsWriter  # noqa: E402
from errors import (  # noqa: E402
    CTX_CONNECT,
    CTX_DOWNLOAD,
    CTX_RECORDINGS,
    CloudLoginError,
    diagnose,
)

PROTOCOL = 1
_write_lock = threading.Lock()


def send(obj: Dict[str, Any]) -> None:
    line = json.dumps(obj, ensure_ascii=False, default=str)
    with _write_lock:
        _PROTOCOL_OUT.write(line + "\n")
        _PROTOCOL_OUT.flush()


class HelperError(Exception):
    def __init__(self, code: str, message: str):
        super().__init__(message)
        self.code = code


# ---------------------------------------------------------------------------
# login with fallback
# ---------------------------------------------------------------------------
_LOCKOUT_HINTS = ("temporary suspension", "device_blocked", "-40404")
_NETWORK_HINTS = (
    "timed out", "timeout", "connection refused", "unreachable", "no route",
    "max retries exceeded", "name or service not known", "getaddrinfo",
    "connection aborted", "connection reset", "failed to establish",
)


def _login_plan(username: str, password: str, cloud: str, prefer: str) -> List[Dict[str, str]]:
    camera = {"method": "camera", "user": username, "password": password, "cloud": cloud or password}
    admin = {"method": "admin", "user": "admin", "password": cloud or password, "cloud": cloud or password}
    if prefer == "camera":
        return [camera, admin]
    if prefer == "admin":
        return [admin, camera]
    # Documented pytapo method first when a separate cloud password was given.
    return [admin, camera] if cloud else [camera, admin]


THUMBS_PER_CALL = 12
# a clip without an image gets no answer, only this timeout
THUMB_TIMEOUT = 2.5
FRESH_SECONDS = 60
STALL_SECONDS = 120
BUSY_CODES = (-52405, -52407, -52417, -52435)
# Two-way audio frame (40 ms of 8 kHz A-law) and the wait after the last one.
TALK_FRAME = 320
TALK_DRAIN_SECONDS = 1.0


def _stream_request(tapo: Tapo, method: str, start: int, end: int) -> Dict[str, Any]:
    if method == "download":
        params = {"download": {"client_id": tapo.getUserID(), "channels": [0], "media_type": 0,
                               "start_time": str(start), "end_time": str(end), "player_id": tapo.playerID}}
    else:
        params = {"playback": {"client_id": tapo.getUserID(), "channels": [0, 1], "scale": "1/1",
                               "start_time": str(start), "end_time": str(end), "event_type": [1, 2]}}
    return {"type": "request", "seq": 1, "params": {**params, "method": "get"}}


_END = object()


async def _next_or_cancel(stream, cancel: threading.Event, stall: float):
    """Next item of `stream`; None once `cancel` is set (checked every 0.25 s),
    _END when the stream ends. Silence longer than `stall` is an error."""
    task = asyncio.ensure_future(stream.__anext__())
    waited = 0.0
    while True:
        done, _ = await asyncio.wait({task}, timeout=0.25)
        if done:
            try:
                return task.result()
            except StopAsyncIteration:
                return _END
        waited += 0.25
        if cancel.is_set() or waited >= stall:
            task.cancel()
            try:
                await task
            except (asyncio.CancelledError, StopAsyncIteration, Exception):  # noqa: BLE001
                pass
            if cancel.is_set():
                return None
            raise HelperError("ERR_CAMERA_TIMEOUT", "The camera stopped sending the recording.")


def _data_url(jpeg: bytes) -> str:
    return "data:image/jpeg;base64," + base64.b64encode(jpeg).decode()


def _event_types(event: Dict[str, Any]) -> List[int]:
    """Main type (alarm_type) first, then the rest of the events_1 bitmask (bit n-1 = type n)."""
    main = int(event.get("alarm_type") or 0)
    # shortcut: events_2 (types 33-64) assumed by analogy, never seen sent
    mask = int(event.get("events_1") or 0) | int(event.get("events_2") or 0) << 32
    seen = [n for n in range(1, 65) if mask >> (n - 1) & 1]
    return ([main] if main else []) + [n for n in seen if n != main]


def _label_clips(clips: List[Dict[str, Any]], events: List[Dict[str, Any]], correction: int) -> None:
    """Each clip takes the types of the event overlapping it most."""
    for c in clips:
        best, overlap = None, 0
        for e in events:
            # pytapo adds the clock correction to event times, not to recordings
            s, t = int(e.get("start_time", 0)) - correction, int(e.get("end_time", 0)) - correction
            o = min(t, c["end"]) - max(s, c["start"])
            if o > overlap:
                best, overlap = e, o
        if best is not None:
            c["types"] = [n for n in _event_types(best) if n != 1]


def _selfcheck_labels() -> None:
    clips = [{"start": 100, "end": 200, "types": []}, {"start": 300, "end": 330, "types": []}]
    _label_clips(clips, [{"start_time": 103, "end_time": 203, "alarm_type": 6, "events_1": 162}], 3)
    assert clips[0]["types"] == [6, 2, 8] and clips[1]["types"] == [], clips


def _parse_space_gb(val: Any) -> Optional[float]:
    """Parse Tapo SD space strings like '59.5GB', '120MB', '1.2TB' into GB."""
    if val is None or val == "":
        return None
    if isinstance(val, (int, float)):
        return float(val) if val >= 0 else None
    s = str(val).strip().upper()
    m = re.match(r"^(\d+(?:\.\d+)?)\s*(TB|GB|MB|KB|B)?$", s)
    if not m:
        return None
    num = float(m.group(1))
    unit = m.group(2) or "GB"
    scale = {"TB": 1024.0, "GB": 1.0, "MB": 1.0 / 1024.0, "KB": 1.0 / (1024.0 ** 2), "B": 1.0 / (1024.0 ** 3)}
    return num * scale[unit]


def _parse_sd_info(raw: Any) -> Dict[str, Any]:
    """Normalize pytapo.getSDCard() (hd_info list or dict) into a UI-friendly summary."""
    entry: Optional[Dict[str, Any]] = None
    items = raw if isinstance(raw, list) else ([raw] if isinstance(raw, dict) else [])
    for item in items:
        if not isinstance(item, dict):
            continue
        inner = item
        if len(item) == 1 and isinstance(next(iter(item.values())), dict):
            inner = next(iter(item.values()))
        if isinstance(inner, dict) and inner:
            entry = inner
            break
    if not entry:
        return {"supported": False}

    detect = str(entry.get("detect_status") or "").strip().lower()
    status = str(entry.get("status") or "").strip().lower()
    if detect == "offline" and not status:
        status = "offline"
    total_gb = _parse_space_gb(entry.get("total_space") or entry.get("video_total_space"))
    free_gb = _parse_space_gb(entry.get("free_space") or entry.get("video_free_space"))
    used_gb = _parse_space_gb(entry.get("used_space"))
    if used_gb is None and total_gb is not None and free_gb is not None:
        used_gb = max(0.0, total_gb - free_gb)
    percent: Optional[float] = None
    raw_pct = entry.get("percent")
    if raw_pct is not None and str(raw_pct).strip() != "":
        try:
            percent = max(0.0, min(100.0, float(str(raw_pct).strip().rstrip("%"))))
        except ValueError:
            percent = None
    if percent is None and total_gb and total_gb > 0 and used_gb is not None:
        percent = max(0.0, min(100.0, (used_gb / total_gb) * 100.0))

    return {
        "supported": True,
        "status": status or "unknown",
        "detectStatus": detect or "online",
        "totalGb": round(total_gb, 2) if total_gb is not None else None,
        "usedGb": round(used_gb, 2) if used_gb is not None else None,
        "freeGb": round(free_gb, 2) if free_gb is not None else None,
        "percent": round(percent, 1) if percent is not None else None,
        "rw": str(entry.get("rw_attr") or ""),
    }


def _selfcheck_sd() -> None:
    parsed = _parse_sd_info([{"hd_info_1": {"status": "normal", "detect_status": "online", "total_space": "59.5GB", "free_space": "15.5GB"}}])
    assert parsed["supported"] and parsed["status"] == "normal" and parsed["usedGb"] == 44.0 and parsed["percent"] == 73.9, parsed
    empty = _parse_sd_info([])
    assert not empty["supported"], empty


class Session:
    def __init__(self) -> None:
        self.root_tapo: Optional[Tapo] = None
        self.root_auth: Dict[str, str] = {}
        self.tapo: Optional[Tapo] = None
        self.is_hub = False
        self.children: List[Dict[str, Any]] = []
        self.child_tapos: Dict[str, Tapo] = {}
        self.active_child_id: Optional[str] = None
        self.time_correction = 0
        self.ptz: Dict[str, Any] = {"pan_tilt": False, "presets": False}
        self.two_way_audio = False
        self._alarm_mode: Optional[str] = None
        self.motor_lock = threading.Lock()
        self.talk_lock = threading.Lock()
        self._talk_thread: Optional[threading.Thread] = None
        self._talk_loop_ref: Optional[asyncio.AbstractEventLoop] = None
        self._talk_queue: Optional[asyncio.Queue] = None
        # Set by a normal stop: let the camera play what it has queued before closing.
        self._talk_drain = False
        # Cancel flag of the download the reader started last. Each download
        # gets its own, so starting one can never wipe a cancel meant for it.
        self.cancel = threading.Event()
        self.busy = threading.Lock()
        # Held by whoever has the camera's recording stream (download or thumbnails).
        self.stream_lock = threading.Lock()
        # Set from the moment a download is read until it ends; thumbnails yield to it.
        self.download_wanted = threading.Event()

    @staticmethod
    def _is_hub_device(tapo: Tapo, basic: Dict[str, Any]) -> bool:
        dtype = str(getattr(tapo, "deviceType", "") or basic.get("device_type") or "").upper()
        model = str(basic.get("device_model") or "").upper()
        return "HUB" in dtype or model.startswith("H100") or model.startswith("H200") or model.startswith("H500")

    @staticmethod
    def _parse_children(raw: Any) -> List[Dict[str, Any]]:
        if isinstance(raw, dict):
            items = raw.get("child_device_list")
            if items is None and isinstance(raw.get("result"), dict):
                items = raw["result"].get("child_device_list")
        elif isinstance(raw, list):
            items = raw
        else:
            items = None
        if not isinstance(items, list):
            return []
        all_devs: List[Dict[str, Any]] = []
        cameras: List[Dict[str, Any]] = []
        for item in items:
            if not isinstance(item, dict):
                continue
            cid = str(item.get("device_id") or "").strip()
            if not cid:
                continue
            alias = str(item.get("device_alias") or item.get("nickname") or "").strip()
            model = str(item.get("device_model") or item.get("model") or "").strip()
            dtype = str(item.get("device_type") or item.get("category") or "").strip()
            entry = {
                "id": cid,
                "alias": alias,
                "model": model,
                "type": dtype,
                "ip": str(item.get("ip") or item.get("device_ip") or "").strip(),
                "status": str(item.get("status") or "online").strip().lower(),
            }
            all_devs.append(entry)
            low = f"{dtype} {model}".lower()
            if any(k in low for k in ("camera", "doorbell", "cam", "c4", "d2")):
                cameras.append(entry)
        return cameras or all_devs

    def _activate_child(self, child_id: str) -> Dict[str, Any]:
        if not self.root_tapo or not self.is_hub:
            raise HelperError("ERR_INPUT", "Not connected to a hub.")
        child_meta = next((c for c in self.children if c["id"] == child_id), None)
        if child_meta is None:
            raise HelperError("ERR_INPUT", f"Unknown child device: {child_id}")
        child = self.child_tapos.get(child_id)
        if child is None:
            # Share the hub's authenticated transport (pytapo >= 3.4.42) so
            # child controllers never re-login or invalidate the hub session.
            child = Tapo(
                host=self.root_auth["host"],
                user=self.root_auth["user"],
                password=self.root_auth["password"],
                cloudPassword=self.root_auth["cloud"],
                childID=child_id,
                transport=self.root_tapo.transport,
                retryStok=True,
            )
            self.child_tapos[child_id] = child
        self.tapo = child
        self.active_child_id = child_id
        self.ptz = {"pan_tilt": False, "presets": False}
        self.two_way_audio = self._detect_two_way_audio(child)
        try:
            self.time_correction = int(child.getTimeCorrection() or 0)
        except Exception:
            self.time_correction = 0
        info = getattr(child, "basicInfo", None) or {}
        basic = info.get("device_info", {}).get("basic_info", {}) if isinstance(info, dict) else {}
        return {
            "child_id": child_id,
            "child_ip": child_meta.get("ip") or "",
            "model": basic.get("device_model") or child_meta.get("model") or "",
            "alias": basic.get("device_alias") or child_meta.get("alias") or "",
            "firmware": basic.get("sw_version") or "",
            "mac": basic.get("mac") or "",
            "time_correction": self.time_correction,
            "two_way_audio": self.two_way_audio,
        }

    def select_child(self, req: Dict[str, Any]) -> Dict[str, Any]:
        child_id = str(req.get("child_id") or "").strip()
        if not child_id:
            raise HelperError("ERR_INPUT", "Child device id is required.")
        self.cancel.set()
        self.talk_stop({})
        return self._activate_child(child_id)

    # -- commands -----------------------------------------------------------
    def connect(self, req: Dict[str, Any]) -> Dict[str, Any]:
        host = str(req.get("host", "")).strip()
        username = str(req.get("username", "")).strip()
        password = str(req.get("password", ""))
        cloud = str(req.get("cloud_password") or "")
        prefer = str(req.get("prefer") or "")
        if not host or not username or not password:
            raise HelperError("ERR_INPUT", "Camera IP, username and password are required.")

        self.root_tapo = None
        self.tapo = None
        self.is_hub = False
        self.children = []
        self.child_tapos = {}
        self.active_child_id = None
        failures: List[str] = []
        last: Optional[Exception] = None
        for attempt in _login_plan(username, password, cloud, prefer):
            try:
                tapo = Tapo(
                    host=host,
                    user=attempt["user"],
                    password=attempt["password"],
                    cloudPassword=attempt["cloud"],
                    retryStok=True,
                )
                info = tapo.getBasicInfo()
            except Exception as exc:  # noqa: BLE001 - classified below
                last = exc
                low = str(exc).lower()
                failures.append(f"{attempt['method']}: {exc}")
                if any(h in low for h in _LOCKOUT_HINTS) or any(h in low for h in _NETWORK_HINTS):
                    break  # another attempt would only extend a lockout / cannot help
                continue

            self.root_tapo = tapo
            self.root_auth = {
                "host": host,
                "user": attempt["user"],
                "password": attempt["password"],
                "cloud": attempt["cloud"],
            }
            self.tapo = tapo
            self.ptz = {"pan_tilt": False, "presets": False}
            basic = (info or {}).get("device_info", {}).get("basic_info", {}) if isinstance(info, dict) else {}

            if self._is_hub_device(tapo, basic):
                try:
                    raw_children = tapo.getChildDevices()
                    self.children = self._parse_children(raw_children)
                    self.is_hub = bool(self.children)
                except Exception as exc:  # noqa: BLE001
                    print(f"hub child list unavailable: {exc}", file=sys.stderr)

            if self.is_hub and self.children:
                try:
                    active = self._activate_child(self.children[0]["id"])
                    return {
                        "login": attempt["method"],
                        "is_hub": True,
                        "hub_model": basic.get("device_model") or "",
                        "hub_alias": basic.get("device_alias") or "",
                        "children": self.children,
                        **active,
                    }
                except Exception as exc:  # noqa: BLE001
                    print(f"hub child activation failed: {exc}", file=sys.stderr)
                    self.is_hub = False
                    self.tapo = tapo

            self.two_way_audio = self._detect_two_way_audio(tapo)
            try:
                self.time_correction = int(tapo.getTimeCorrection() or 0)
            except Exception:
                self.time_correction = 0
            return {
                "login": attempt["method"],
                "is_hub": False,
                "children": [],
                "model": basic.get("device_model") or "",
                "alias": basic.get("device_alias") or "",
                "firmware": basic.get("sw_version") or "",
                "mac": basic.get("mac") or "",
                "time_correction": self.time_correction,
                "two_way_audio": self.two_way_audio,
            }

        detail = "; ".join(failures) or str(last)
        diag = diagnose(CloudLoginError(detail), CTX_CONNECT)
        raise HelperError(diag.code, detail)

    def _need(self) -> Tapo:
        if self.tapo is None:
            raise HelperError("ERR_SD_NOT_AUTHENTICATED", "Not connected to the camera.")
        return self.tapo

    def recording_dates(self, req: Dict[str, Any]) -> List[str]:
        tapo = self._need()
        today = datetime.date.today().strftime("%Y%m%d")
        raw = tapo.getRecordingsList(start_date="20200101", end_date=today)
        dates: List[str] = []
        for item in raw if isinstance(raw, list) else []:
            if isinstance(item, dict):
                inner = item
                if len(item) == 1 and isinstance(next(iter(item.values())), dict):
                    inner = next(iter(item.values()))
                d = inner.get("date") or inner.get("search_date") or item.get("date")
            else:
                d = item
            d = str(d or "")
            if len(d) == 8 and d.isdigit():
                fmt = f"{d[0:4]}-{d[4:6]}-{d[6:8]}"
                if fmt not in dates:
                    dates.append(fmt)
        dates.sort(reverse=True)
        return dates

    def list_recordings(self, req: Dict[str, Any]) -> List[Dict[str, Any]]:
        tapo = self._need()
        date = str(req.get("date", "")).replace("-", "").strip()
        if len(date) != 8:
            raise HelperError("ERR_INPUT", "Date must be YYYY-MM-DD.")
        raw = tapo.getRecordings(date)
        clips: List[Dict[str, Any]] = []
        for item in raw if isinstance(raw, list) else []:
            data = item
            if isinstance(item, dict) and len(item) == 1 and isinstance(next(iter(item.values())), dict):
                data = next(iter(item.values()))
            if not isinstance(data, dict):
                continue
            try:
                start = int(data.get("startTime", data.get("start_time", 0)) or 0)
                end = int(data.get("endTime", data.get("end_time", 0)) or 0)
            except (TypeError, ValueError):
                continue
            if start <= 0 or end <= start:
                continue
            kind = str(data.get("vedio_type") or data.get("video_type") or data.get("type") or "1")
            clips.append({"start": start, "end": end, "motion": kind != "1", "types": []})
        clips.sort(key=lambda c: c["start"])
        if clips:
            try:
                events = tapo.getEvents(clips[0]["start"] - 60, clips[-1]["end"] + 60)
            except Exception as exc:  # noqa: BLE001 - older firmware has no detection list
                print(f"detection list unavailable: {exc}", file=sys.stderr)
                events = []
            _label_clips(clips, events, self.time_correction)
        return clips

    def thumbnails(self, req: Dict[str, Any]) -> Dict[str, Optional[str]]:
        """Data URLs of the camera's detection images, cached as <dir>/<start>.jpg.
        Emits each image via a 'thumbnail' event as soon as it is ready so the UI
        never waits for an entire batch; the reply carries them all too (the page
        shows them from it). A missing key means "ask again later"."""
        tapo = self._need()
        folder = str(req["dir"])
        os.makedirs(folder, exist_ok=True)
        out: Dict[str, Optional[str]] = {}
        missing: List[int] = []
        for start in [int(s) for s in req.get("starts", [])][:THUMBS_PER_CALL]:
            path = os.path.join(folder, f"{start}.jpg")
            if os.path.exists(path):
                with open(path, "rb") as f:
                    url = _data_url(f.read())
                out[str(start)] = url
                send({"event": "thumbnail", "start": start, "url": url})
            else:
                missing.append(start)
        # The camera serves one recording stream at a time and downloads come
        # first: skip while one runs (missing keys are asked again later).
        if not missing or self.download_wanted.is_set() or not self.stream_lock.acquire(blocking=False):
            return out
        try:
            uid = tapo.getUserID()  # may log in with an event loop of its own: cache it before ours

            async def fetch_one(session, seq: int, start: int) -> None:
                payload = json.dumps({
                    "type": "request",
                    "seq": seq,
                    "params": {
                        "download": {
                            "client_id": uid,
                            "channels": [0],
                            "media_type": 2,
                            "start_time": str(start),
                            "player_id": tapo.playerID,
                        },
                        "method": "get",
                    },
                })
                image: Optional[bytes] = None
                stream = session.transceive(payload, no_data_timeout=THUMB_TIMEOUT)
                try:
                    async for resp in stream:
                        if resp.mimetype == "image/jpeg":
                            image = bytes(resp.plaintext)
                            # Stop as soon as the JPEG arrives: some firmware never sends
                            # stream_status=finished and would burn the full timeout.
                            break
                        if resp.mimetype == "application/json":
                            try:
                                data = json.loads(resp.plaintext.decode())
                            except (ValueError, AttributeError):
                                continue
                            params = data.get("params") or {}
                            if data.get("type") == "response" and params.get("error_code", 0) not in (0, None):
                                break
                            if params.get("event_type") == "stream_status" and params.get("status") == "finished":
                                break
                finally:
                    try:
                        await stream.aclose()
                    except Exception:  # noqa: BLE001
                        pass
                url = _data_url(image) if image else None
                out[str(start)] = url
                if image:
                    with open(os.path.join(folder, f"{start}.jpg"), "wb") as f:
                        f.write(image)
                send({"event": "thumbnail", "start": start, "url": url})

            async def fetch() -> None:
                if tapo.childID is not None:
                    # Hub child devices require start_time in the media session query params.
                    for seq, start in enumerate(missing, start=1):
                        if self.download_wanted.is_set():
                            print("thumbnails stopped for a download", file=sys.stderr)
                            return
                        session = tapo.getMediaSession(StreamType.Download, start_time=str(start))
                        session.set_window_size(50)
                        async with session:
                            await fetch_one(session, seq, start)
                    return
                session = tapo.getMediaSession(StreamType.Download)
                session.set_window_size(50)
                async with session:
                    for seq, start in enumerate(missing, start=1):
                        if self.download_wanted.is_set():
                            print("thumbnails stopped for a download", file=sys.stderr)
                            return
                        await fetch_one(session, seq, start)

            asyncio.run(fetch())
        except Exception as exc:  # noqa: BLE001 - camera busy: asked again later
            print(f"thumbnails unavailable: {exc}", file=sys.stderr)
        finally:
            self.stream_lock.release()
        return out

    def download(self, req: Dict[str, Any], progress: Callable[[Dict[str, Any]], None]) -> Dict[str, Any]:
        tapo = self._need()
        start, end = int(req["start"]), int(req["end"])
        path = os.path.abspath(str(req["path"]))
        os.makedirs(os.path.dirname(path), exist_ok=True)
        if time.time() - FRESH_SECONDS - self.time_correction < end:
            raise HelperError("ERR_DOWNLOAD_EMPTY", "The recording is still in progress.")
        cancel: threading.Event = req.get("_cancel") or threading.Event()
        name = os.path.basename(path)
        if not self.busy.acquire(blocking=False):
            raise HelperError("ERR_CAMERA_BUSY", "Another download is already running.")
        try:
            # Wait for a thumbnail fetch to let go of the camera (it stops between images).
            waited = time.monotonic()
            while not self.stream_lock.acquire(timeout=0.2):
                if cancel.is_set():
                    raise HelperError("ERR_DOWNLOAD_CANCELLED", "Download cancelled.")
            try:
                if time.monotonic() - waited > 0.5:
                    print(f"download {name}: camera free after {time.monotonic() - waited:.1f}s", file=sys.stderr)
                # .part marks it unfinished; the app deletes both files on failure
                open(path + ".part", "wb").close()
                with open(path, "wb") as out:
                    # getUserID() may log in with an event loop of its own, so not inside ours
                    requests = [_stream_request(tapo, m, start, end) for m in ("download", "playback")]
                    writer = TsWriter(out)
                    began = time.monotonic()
                    print(f"download {name}: started ({end - start}s of video)", file=sys.stderr)
                    asyncio.run(self._download(tapo, requests, start, end - start, writer, progress, cancel, name))
            finally:
                self.stream_lock.release()
        finally:
            self.busy.release()

        if cancel.is_set():
            print(f"download {name}: cancelled", file=sys.stderr)
            raise HelperError("ERR_DOWNLOAD_CANCELLED", "Download cancelled.")
        size = os.path.getsize(path)
        print(f"download {name}: done, {size / 1048576:.1f} MB, {writer.seconds:.0f}s of video"
              f" in {time.monotonic() - began:.1f}s", file=sys.stderr)
        if size <= 1024:
            raise HelperError("ERR_DOWNLOAD_EMPTY", f"The camera sent no video for this clip ({name}).")
        os.remove(path + ".part")
        return {"path": path, "bytes": size}

    async def _download(self, tapo, requests, start, total, writer, progress, cancel, name) -> None:
        began = time.monotonic()
        for req in requests:
            method = next(iter(req["params"]))
            last_report = 0.0
            session = (
                tapo.getMediaSession(StreamType.Download, start_time=str(start))
                if tapo.childID is not None
                else tapo.getMediaSession(StreamType.Download)
            )
            session.set_window_size(200)
            async with session:
                # No pytapo timeout: on 10 s of silence it would end the stream
                # quietly and a cut-off clip would pass for a finished one.
                # STALL_SECONDS below turns silence into an error instead.
                stream = session.transceive(json.dumps(req), no_data_timeout=None)
                try:
                    while True:
                        resp = await _next_or_cancel(stream, cancel, STALL_SECONDS)
                        if resp is None:  # cancelled
                            return
                        if resp is _END:
                            return
                        if writer.out.tell() == 0 and resp.mimetype == "video/mp2t":
                            print(f"download {name}: first data after {time.monotonic() - began:.1f}s ({method})",
                                  file=sys.stderr)
                        if resp.mimetype == "video/mp2t":
                            done = writer.feed(resp.plaintext)
                            now = time.monotonic()
                            if now - last_report >= 0.5:
                                last_report = now
                                progress({"action": "Downloading", "progress": min(done, total), "total": total})
                            # playback runs at 1x and past end_time; download stops by itself
                            if method == "playback" and done >= total:
                                return
                        elif resp.mimetype == "application/json":
                            try:
                                msg = json.loads(resp.plaintext.decode())
                            except ValueError:
                                continue
                            params = msg.get("params") or {}
                            code = params.get("error_code")
                            if msg.get("type") == "response" and code in BUSY_CODES:
                                raise HelperError("ERR_CAMERA_BUSY", f"Camera busy (code {code}).")
                            if msg.get("type") == "response" and code not in (0, None):
                                if method == "download" and writer.out.tell() == 0:
                                    break  # older firmware: no download request, use playback
                                raise HelperError("ERR_DOWNLOAD_FAILED", f"Camera refused the recording (code {code}).")
                            if params.get("event_type") == "stream_status" and params.get("status") == "finished":
                                return
                finally:
                    await stream.aclose()


    # -- pan / tilt -----------------------------------------------------------
    # Only offered when the camera reports a motor. Moves are small relative
    # steps; the camera's firmware stops at its own mechanical limits and
    # answers with an error there, which is reported, never retried.
    STEP_MAX = 30

    @staticmethod
    def _capability(raw: Any) -> Optional[Dict[str, Any]]:
        """Find motor.capability in a reply, wrapped in "result" or not."""
        if not isinstance(raw, dict):
            return None
        for root in (raw, raw.get("result") if isinstance(raw.get("result"), dict) else None):
            cap = (root or {}).get("motor", {}).get("capability") if root else None
            if isinstance(cap, dict) and cap:
                return cap
        return None

    def ptz_info(self, req: Dict[str, Any]) -> Dict[str, Any]:
        tapo = self._need()
        pan_tilt = presets = False
        how = "none"

        # 1. The capability request, wrapped the way current firmware accepts
        #    (pytapo's own getMotorCapability sends it bare, which newer C200
        #    firmware rejects with -40209).
        attempts = (
            ("wrapped", lambda: tapo.executeFunction("getMotorCapability", {"motor": {"name": ["capability"]}})),
            ("pytapo", tapo.getMotorCapability),
        )
        for name, ask in attempts:
            try:
                cap = self._capability(ask())
            except Exception as exc:
                print(f"motor capability ({name}) failed: {exc}", file=sys.stderr)
                continue
            if cap is not None:
                on = lambda k: str(cap.get(k, "0")) == "1"  # noqa: E731
                pan_tilt = on("relative_move_supported") or on("absolute_move_supported")
                presets = pan_tilt and on("preset_supported")
                how = f"capability ({name})"
                break

        # 2. Only motorised cameras keep a saved-positions list; if the camera
        #    answers with one, it can turn.
        listed: List[Dict[str, str]] = []
        if presets or how == "none":
            listed = self._list_presets(tapo)
            if listed and how == "none":
                pan_tilt = presets = True
                how = "saved positions list"

        print(f"pan/tilt: {pan_tilt} (found by {how})", file=sys.stderr)
        self.ptz = {"pan_tilt": pan_tilt, "presets": presets}
        return {"panTilt": pan_tilt, "presetsSupported": presets, "presets": listed, "detectedBy": how}

    @staticmethod
    def _list_presets(tapo: Tapo) -> List[Dict[str, str]]:
        try:
            raw_presets = tapo.executeFunction("getPresetConfig", {"preset": {"name": ["preset"]}})
            found = tapo.processPresetsResponse(raw_presets) or {}
            tapo.presets = found
            return [{"id": str(k), "name": str(v)} for k, v in found.items()]
        except Exception as exc:  # noqa: BLE001
            print(f"saved positions unavailable: {exc}", file=sys.stderr)
            return []

    def ptz_save_preset(self, req: Dict[str, Any]) -> Dict[str, Any]:
        tapo = self._need()
        if not self.ptz.get("presets"):
            raise HelperError("ERR_PTZ_UNSUPPORTED", "This camera has no saved positions.")
        name = str(req.get("name", "")).strip()[:32]
        if not name:
            raise HelperError("ERR_INPUT", "Position name is required.")
        if not self.motor_lock.acquire(blocking=False):
            raise HelperError("ERR_PTZ_BUSY", "The camera is still moving.")
        try:
            # Note: Tapo's firmware RPC method is literally spelled "addMotorPostion".
            tapo.executeFunction(
                "addMotorPostion",
                {"preset": {"set_preset": {"name": name, "save_ptz": "1"}}},
            )
            listed = self._list_presets(tapo)
        except Exception as exc:  # noqa: BLE001
            raise HelperError("ERR_PTZ_PRESET_SAVE", str(exc))
        finally:
            self.motor_lock.release()
        return {"presets": listed}

    def ptz_delete_preset(self, req: Dict[str, Any]) -> Dict[str, Any]:
        tapo = self._need()
        if not self.ptz.get("presets"):
            raise HelperError("ERR_PTZ_UNSUPPORTED", "This camera has no saved positions.")
        preset_id = str(req.get("preset_id", "")).strip()
        if not preset_id:
            raise HelperError("ERR_INPUT", "Saved position id is required.")
        if not self.motor_lock.acquire(blocking=False):
            raise HelperError("ERR_PTZ_BUSY", "The camera is still moving.")
        try:
            tapo.executeFunction(
                "deletePreset",
                {"preset": {"remove_preset": {"id": [preset_id]}}},
            )
            listed = self._list_presets(tapo)
        except Exception as exc:  # noqa: BLE001
            raise HelperError("ERR_PTZ_PRESET_DELETE", str(exc))
        finally:
            self.motor_lock.release()
        return {"presets": listed}

    def ptz_move(self, req: Dict[str, Any]) -> Dict[str, Any]:
        tapo = self._need()
        if not self.ptz.get("pan_tilt"):
            raise HelperError("ERR_PTZ_UNSUPPORTED", "This camera has no pan and tilt motor.")
        try:
            dx = max(-self.STEP_MAX, min(self.STEP_MAX, int(req.get("dx", 0))))
            dy = max(-self.STEP_MAX, min(self.STEP_MAX, int(req.get("dy", 0))))
        except (TypeError, ValueError):
            raise HelperError("ERR_INPUT", "dx and dy must be whole numbers.")
        if dx == 0 and dy == 0:
            return {}
        if not self.motor_lock.acquire(blocking=False):
            raise HelperError("ERR_PTZ_BUSY", "The camera is still moving.")
        started = time.monotonic()
        try:
            tapo.moveMotor(dx, dy)
        except Exception as exc:
            print(f"pan/tilt move {dx},{dy} failed after {time.monotonic() - started:.1f}s: {exc}", file=sys.stderr)
            raise HelperError("ERR_PTZ_MOVE", str(exc))
        finally:
            self.motor_lock.release()
        print(f"pan/tilt move {dx},{dy} answered in {time.monotonic() - started:.1f}s", file=sys.stderr)
        return {}

    def ptz_goto(self, req: Dict[str, Any]) -> Dict[str, Any]:
        tapo = self._need()
        if not self.ptz.get("presets"):
            raise HelperError("ERR_PTZ_UNSUPPORTED", "This camera has no saved positions.")
        preset_id = str(req.get("preset_id", "")).strip()
        if not preset_id:
            raise HelperError("ERR_INPUT", "Saved position id is required.")
        if not self.motor_lock.acquire(blocking=False):
            raise HelperError("ERR_PTZ_BUSY", "The camera is still moving.")
        started = time.monotonic()
        try:
            # Call motorMoveToPreset directly so integer preset IDs from firmware
            # never trip pytapo.setPreset()'s `str(id) in self.presets` check.
            tapo.executeFunction("motorMoveToPreset", {"preset": {"goto_preset": {"id": preset_id}}})
        except Exception as exc:
            msg = str(exc)
            print(f"saved position {preset_id} failed after {time.monotonic() - started:.1f}s: {msg}", file=sys.stderr)
            if "-64321" in msg or "-64302" in msg:
                raise HelperError("ERR_PTZ_PRESET_MISSING", msg)
            raise HelperError("ERR_PTZ_MOVE", msg)
        finally:
            self.motor_lock.release()
        print(f"saved position {preset_id} answered in {time.monotonic() - started:.1f}s", file=sys.stderr)
        return {}

    # -- two-way audio --------------------------------------------------------
    @staticmethod
    def _has_section(raw: Any, group: str, key: str) -> bool:
        if not isinstance(raw, dict):
            return False
        for root in (raw, raw.get("result") if isinstance(raw.get("result"), dict) else None):
            sec = (root or {}).get(group, {}).get(key) if root else None
            if isinstance(sec, dict) and sec:
                return True
        return False

    def _detect_two_way_audio(self, tapo: Tapo) -> bool:
        """True when the camera reports a built-in speaker (checked during login)."""
        # Modern firmware rejects pytapo's own getAudioConfig/getAudioSpec with -40209
        # because they embed `"method": "get"` inside params; use the exact format
        # pytapo.getMost() sends first, then fall back to the legacy methods.
        checks = (
            (
                "audio_config.speaker (wrapped)",
                lambda: tapo.executeFunction(
                    "getAudioConfig",
                    {"audio_config": {"name": ["speaker", "microphone", "record_audio"]}},
                ),
                "audio_config",
                "speaker",
            ),
            (
                "audio_capability.device_speaker (wrapped)",
                lambda: tapo.executeFunction(
                    "getAudioSpec",
                    {"audio_capability": {"name": ["device_speaker", "device_microphone"]}},
                ),
                "audio_capability",
                "device_speaker",
            ),
            ("audio_capability.device_speaker", tapo.getAudioSpec, "audio_capability", "device_speaker"),
            ("audio_config.speaker", tapo.getAudioConfig, "audio_config", "speaker"),
        )
        for label, ask, group, key in checks:
            try:
                if self._has_section(ask(), group, key):
                    print(f"two-way audio: True (found by {label})", file=sys.stderr)
                    return True
            except Exception as exc:  # noqa: BLE001
                print(f"two-way audio check ({label}) failed: {exc}", file=sys.stderr)
        print("two-way audio: False", file=sys.stderr)
        return False

    @staticmethod
    def _enqueue_audio(queue: asyncio.Queue, chunk: Optional[bytes]) -> None:
        if chunk is None:
            while queue.full():
                try:
                    queue.get_nowait()
                except asyncio.QueueEmpty:
                    break
            try:
                queue.put_nowait(None)
            except asyncio.QueueFull:
                pass
            return
        if queue.full():
            try:
                queue.get_nowait()  # drop oldest so real-time voice never lags
            except asyncio.QueueEmpty:
                pass
        try:
            queue.put_nowait(chunk)
        except asyncio.QueueFull:
            pass

    async def _talk_runner(self, tapo: Tapo, ready: threading.Event, err_box: List[Optional[BaseException]]) -> None:
        loop = asyncio.get_running_loop()
        # 6 chunks of 40 ms: at most 240 ms behind before the oldest is dropped.
        queue: asyncio.Queue = asyncio.Queue(maxsize=6)
        started = False
        chunks_sent = 0
        bytes_sent = 0
        samples_sent = 0  # A-law: one byte per sample
        try:
            async with Talk(tapo) as talk:
                self._talk_loop_ref = loop
                self._talk_queue = queue
                started = True
                ready.set()
                print("two-way audio: started", file=sys.stderr)
                while True:
                    chunk = await queue.get()
                    if chunk is None:
                        if self._talk_drain:
                            await asyncio.sleep(TALK_DRAIN_SECONDS)
                        break
                    # go2rtc's Tapo backchannel timestamps: 8 kHz sample count, the
                    # first two 40 ms frames both at zero (as pytapo's own playback).
                    await talk.write(chunk, pts=max(0, samples_sent - TALK_FRAME))
                    samples_sent += len(chunk)
                    chunks_sent += 1
                    bytes_sent += len(chunk)
        except BaseException as exc:  # noqa: BLE001
            if not started:
                err_box[0] = exc
                ready.set()
            else:
                print(f"two-way audio ended with error: {exc}", file=sys.stderr)
                send({"event": "talk_stopped", "code": "ERR_TALK_FAILED", "message": str(exc)})
        finally:
            self._talk_loop_ref = None
            self._talk_queue = None
            if started:
                print(f"two-way audio: stopped (sent {chunks_sent} chunks, {bytes_sent} bytes)", file=sys.stderr)

    def talk_start(self, req: Dict[str, Any]) -> Dict[str, Any]:
        tapo = self._need()
        if not self.two_way_audio:
            raise HelperError("ERR_TALK_UNSUPPORTED", "This camera does not report a speaker.")
        with self.talk_lock:
            if self._talk_thread is not None and self._talk_thread.is_alive():
                return {"active": True}
            ready = threading.Event()
            err_box: List[Optional[BaseException]] = [None]
            thread = threading.Thread(
                target=lambda: asyncio.run(self._talk_runner(tapo, ready, err_box)),
                daemon=True,
            )
            self._talk_thread = thread
            thread.start()
        if not ready.wait(timeout=12.0):
            self.talk_stop({})
            raise HelperError("ERR_CAMERA_TIMEOUT", "The camera did not open the speaker connection in time.")
        if err_box[0] is not None:
            exc = err_box[0]
            low = str(exc).lower()
            if "already in use" in low or any(str(c) in low for c in BUSY_CODES):
                raise HelperError("ERR_TALK_BUSY", str(exc))
            if "refused talk" in low or "-40209" in low or "-40106" in low:
                raise HelperError("ERR_TALK_UNSUPPORTED", str(exc))
            raise HelperError("ERR_TALK_FAILED", str(exc))
        return {"active": True}

    def talk_audio(self, req: Dict[str, Any]) -> None:
        loop = self._talk_loop_ref
        queue = self._talk_queue
        if loop is None or queue is None or loop.is_closed():
            return
        raw = req.get("data")
        if not isinstance(raw, str) or not raw:
            return
        try:
            chunk = base64.b64decode(raw)
        except Exception:  # noqa: BLE001
            return
        if not chunk:
            return
        try:
            loop.call_soon_threadsafe(self._enqueue_audio, queue, chunk)
        except RuntimeError:
            pass

    def talk_stop(self, req: Dict[str, Any], drain: bool = False) -> Dict[str, Any]:
        """drain: the user let go of talk; wait for the camera to play the last words.
        Disconnect and shutdown close at once."""
        with self.talk_lock:
            self._talk_drain = drain
            loop = self._talk_loop_ref
            queue = self._talk_queue
            thread = self._talk_thread
            self._talk_thread = None
        if loop is not None and queue is not None and not loop.is_closed():
            try:
                loop.call_soon_threadsafe(self._enqueue_audio, queue, None)
            except RuntimeError:
                pass
        if thread is not None and thread.is_alive():
            thread.join(timeout=4.0)
        return {}

    def privacy_info(self, req: Dict[str, Any]) -> Dict[str, Any]:
        tapo = self._need()
        try:
            raw = tapo.getPrivacyMode()
            if isinstance(raw, dict) and "enabled" in raw:
                return {"supported": True, "enabled": str(raw.get("enabled")).lower() == "on"}
        except Exception as exc:  # noqa: BLE001
            print(f"privacy mode unavailable: {exc}", file=sys.stderr)
        return {"supported": False, "enabled": False}

    def set_privacy(self, req: Dict[str, Any]) -> Dict[str, Any]:
        tapo = self._need()
        enabled = bool(req.get("enabled"))
        if enabled:
            self.talk_stop({})
        try:
            tapo.setPrivacyMode(enabled)
        except Exception as exc:  # noqa: BLE001
            raise HelperError("ERR_PRIVACY_FAILED", str(exc))
        return {"enabled": enabled}

    def alarm_info(self, req: Dict[str, Any]) -> Dict[str, Any]:
        """Probe whether the camera's firmware actually accepts manual siren commands.
        Modern firmware on some models (e.g. C200) exposes motion-alarm config via
        getAlertConfig but rejects manual siren commands with -40209; only show the
        Siren button when the camera accepts a harmless stop/status probe."""
        tapo = self._need()
        self._alarm_mode = None
        # 1. Newer / Hub child cameras: getSirenStatus -> setSirenStatus
        try:
            res = tapo.executeFunction("getSirenStatus", {"msg_alarm": {}})
            if isinstance(res, dict):
                self._alarm_mode = "siren_status"
                print("manual siren: True (found by getSirenStatus)", file=sys.stderr)
                return {"supported": True}
        except Exception:  # noqa: BLE001
            pass
        # 2. Standalone cameras with manual_msg_alarm: a silent stop probes support
        #    without sounding the siren.
        try:
            res = tapo.stopManualAlarm()
            if not (isinstance(res, dict) and res.get("error_code") not in (0, None)):
                self._alarm_mode = "manual_alarm"
                print("manual siren: True (found by manual_msg_alarm)", file=sys.stderr)
                return {"supported": True}
        except Exception as exc:  # noqa: BLE001
            print(f"manual siren unsupported on this firmware: {exc}", file=sys.stderr)
        return {"supported": False}

    def set_alarm(self, req: Dict[str, Any]) -> Dict[str, Any]:
        tapo = self._need()
        active = bool(req.get("active"))
        try:
            if self._alarm_mode == "siren_status":
                tapo.setSirenStatus(active)
            elif self._alarm_mode == "manual_alarm":
                res = tapo.startManualAlarm() if active else tapo.stopManualAlarm()
                if isinstance(res, dict) and res.get("error_code") not in (0, None):
                    raise RuntimeError(f"Camera returned error_code={res.get('error_code')}: {json.dumps(res)}")
            else:
                self._try_control([
                    lambda: tapo.setSirenStatus(active),
                    lambda: tapo.startManualAlarm() if active else tapo.stopManualAlarm(),
                ])
        except Exception as exc:  # noqa: BLE001
            raise HelperError("ERR_ALARM_FAILED", str(exc))
        return {"active": active}

    @staticmethod
    def _extract_section(raw: Any, group: str, key: str) -> Optional[Dict[str, Any]]:
        if not isinstance(raw, dict):
            return None
        for root in (raw, raw.get("result") if isinstance(raw.get("result"), dict) else None):
            sec = (root or {}).get(group, {}).get(key) if root else None
            if isinstance(sec, dict) and sec:
                return sec
        return None

    def camera_controls(self, req: Dict[str, Any]) -> Dict[str, Any]:
        """Probe optional quick camera controls (LED, night vision, image flip, speaker/mic)."""
        tapo = self._need()
        out: Dict[str, Any] = {
            "led": {"supported": False, "enabled": False},
            "nightVision": {"supported": False, "mode": "auto"},
            "flip": {"supported": False, "enabled": False},
            "speaker": {"supported": False, "volume": 50},
            "microphone": {"supported": False, "volume": 50, "mute": False},
        }
        try:
            led = tapo.getLED()
            if isinstance(led, dict) and "enabled" in led:
                out["led"] = {"supported": True, "enabled": str(led.get("enabled")).lower() == "on"}
        except Exception:  # noqa: BLE001
            pass

        try:
            nv = tapo.getDayNightMode()
            if isinstance(nv, str) and nv.lower() in ("auto", "on", "off"):
                out["nightVision"] = {"supported": True, "mode": nv.lower()}
        except Exception:  # noqa: BLE001
            pass

        try:
            flip = tapo.getImageFlipVertical()
            if isinstance(flip, bool):
                out["flip"] = {"supported": True, "enabled": flip}
        except Exception:  # noqa: BLE001
            try:
                rot = tapo.getRotationStatus()
                sw = self._extract_section(rot, "image", "switch")
                if sw and "flip_type" in sw:
                    out["flip"] = {"supported": True, "enabled": str(sw["flip_type"]).lower() == "center"}
            except Exception:  # noqa: BLE001
                pass

        audio_raw = None
        for ask in (
            lambda: tapo.executeFunction("getAudioConfig", {"audio_config": {"name": ["speaker", "microphone", "record_audio"]}}),
            tapo.getAudioConfig,
        ):
            try:
                audio_raw = ask()
                if isinstance(audio_raw, dict) and audio_raw:
                    break
            except Exception:  # noqa: BLE001
                continue
        if isinstance(audio_raw, dict):
            sp = self._extract_section(audio_raw, "audio_config", "speaker")
            if sp and "volume" in sp:
                try:
                    out["speaker"] = {"supported": True, "volume": max(0, min(100, int(sp["volume"])))}
                except (TypeError, ValueError):
                    pass
            mic = self._extract_section(audio_raw, "audio_config", "microphone")
            if mic and ("volume" in mic or "mute" in mic):
                try:
                    vol = max(0, min(100, int(mic.get("volume", 50))))
                except (TypeError, ValueError):
                    vol = 50
                out["microphone"] = {
                    "supported": True,
                    "volume": vol,
                    "mute": str(mic.get("mute", "off")).lower() == "on",
                }
        return out

    @staticmethod
    def _try_control(attempts: List[Callable[[], Any]], label: str = "") -> None:
        last: Optional[Exception] = None
        for idx, fn in enumerate(attempts, start=1):
            try:
                res = fn()
                if isinstance(res, dict) and res.get("error_code") not in (0, None):
                    raise RuntimeError(f"Camera returned error_code={res.get('error_code')}: {json.dumps(res)}")
                if label:
                    print(f"camera control {label}: ok (attempt {idx})", file=sys.stderr)
                return
            except Exception as exc:  # noqa: BLE001
                if label:
                    print(f"camera control {label}: attempt {idx} failed: {exc}", file=sys.stderr)
                last = exc
        if last is not None:
            raise last

    def set_camera_control(self, req: Dict[str, Any]) -> Dict[str, Any]:
        tapo = self._need()
        control = str(req.get("control") or "").strip()
        value = req.get("value")
        try:
            if control == "led":
                enabled = bool(value)
                self._try_control([
                    lambda: tapo.setLEDEnabled(enabled),
                    lambda: tapo.performRequest({"method": "set", "led": {"config": {"enabled": "on" if enabled else "off"}}}),
                ], f"led={enabled}")
                return {"control": control, "value": enabled}
            if control == "night_vision":
                mode = str(value or "").lower()
                if mode not in ("auto", "on", "off"):
                    raise HelperError("ERR_INPUT", f"Invalid night vision mode: {mode}")
                self._try_control([
                    lambda: tapo.setDayNightMode(mode),
                    lambda: tapo.setDayNightModeConfig(mode),
                    lambda: tapo.performRequest({"method": "set", "image": {"common": {"inf_type": mode}}}),
                ], f"night_vision={mode}")
                return {"control": control, "value": mode}
            if control == "flip":
                enabled = bool(value)
                flip_val = "center" if enabled else "off"
                self._try_control([
                    lambda: tapo.setRotationStatus(flip_val),
                    lambda: tapo.performRequest({"method": "set", "image": {"switch": {"flip_type": flip_val}}}),
                    lambda: tapo.setImageFlipVertical(enabled),
                ], f"flip={enabled}")
                return {"control": control, "value": enabled}
            if control == "speaker_volume":
                vol = max(0, min(100, int(value)))
                self._try_control([
                    lambda: tapo.executeFunction("setSpeakerVolume", {"audio_config": {"speaker": {"volume": str(vol)}}}),
                    lambda: tapo.executeFunction("setSpeakerVolume", {"audio_config": {"speaker": {"volume": vol}}}),
                    lambda: tapo.performRequest({"method": "set", "audio_config": {"speaker": {"volume": str(vol)}}}),
                    lambda: tapo.setSpeakerVolume(vol),
                ], f"speaker_volume={vol}")
                return {"control": control, "value": vol}
            if control == "mic_volume":
                vol = max(0, min(100, int(value)))
                self._try_control([
                    lambda: tapo.executeFunction("setMicrophoneVolume", {"audio_config": {"microphone": {"volume": str(vol)}}}),
                    lambda: tapo.executeFunction("setMicrophoneVolume", {"audio_config": {"microphone": {"volume": vol}}}),
                    lambda: tapo.performRequest({"method": "set", "audio_config": {"microphone": {"volume": str(vol)}}}),
                    lambda: tapo.setMicrophone(volume=vol),
                ], f"mic_volume={vol}")
                return {"control": control, "value": vol}
            if control == "mic_mute":
                muted = bool(value)
                flag = "on" if muted else "off"
                self._try_control([
                    lambda: tapo.executeFunction("setMicrophoneVolume", {"audio_config": {"microphone": {"mute": flag}}}),
                    lambda: tapo.performRequest({"method": "set", "audio_config": {"microphone": {"mute": flag}}}),
                    lambda: tapo.setMicrophone(mute=muted),
                ], f"mic_mute={muted}")
                return {"control": control, "value": muted}
            raise HelperError("ERR_INPUT", f"Unknown camera control: {control}")
        except HelperError:
            raise
        except Exception as exc:  # noqa: BLE001
            raise HelperError("ERR_CAMERA_CONTROL", str(exc))

    def sd_info(self, req: Dict[str, Any]) -> Dict[str, Any]:
        tapo = self._need()
        targets = [tapo]
        if self.is_hub and self.root_tapo is not None and self.root_tapo is not tapo:
            targets.append(self.root_tapo)
        for target in targets:
            try:
                raw = target.getSDCard()
                info = _parse_sd_info(raw)
                if info.get("supported"):
                    return info
            except Exception as exc:  # noqa: BLE001
                print(f"sd card info unavailable: {exc}", file=sys.stderr)
        if self.is_hub and self.root_tapo is not None:
            try:
                raw = self.root_tapo.getHubStorage()
                hub_storage = (raw or {}).get("hub_manage", {}).get("hub_storage_info") if isinstance(raw, dict) else raw
                info = _parse_sd_info(hub_storage)
                if info.get("supported"):
                    return info
            except Exception as exc:  # noqa: BLE001
                print(f"hub storage info unavailable: {exc}", file=sys.stderr)
        return {"supported": False}

    def reboot(self, req: Dict[str, Any]) -> Dict[str, Any]:
        tapo = self._need()
        tapo.reboot()
        # The camera drops off the network for about a minute; this session is gone.
        self.disconnect({})
        return {}

    def disconnect(self, req: Dict[str, Any]) -> Dict[str, Any]:
        self.cancel.set()
        self.talk_stop({})
        self.two_way_audio = False
        self.tapo = None
        self.root_tapo = None
        self.root_auth = {}
        self.is_hub = False
        self.children = []
        self.child_tapos = {}
        self.active_child_id = None
        return {}


# ---------------------------------------------------------------------------
# dispatch
# ---------------------------------------------------------------------------
def _error_reply(req_id: Any, exc: BaseException, ctx: str) -> Dict[str, Any]:
    if isinstance(exc, HelperError):
        code, message = exc.code, str(exc)
    else:
        code, message = diagnose(exc, ctx).code, f"{type(exc).__name__}: {exc}"
        traceback.print_exc(file=sys.stderr)
    return {"id": req_id, "ok": False, "code": code, "message": message}


def main() -> None:
    session = Session()
    contexts = {"connect": CTX_CONNECT, "download": CTX_DOWNLOAD}

    def run(req: Dict[str, Any]) -> None:
        req_id = req.get("id")
        cmd = req.get("cmd")
        try:
            if cmd == "hello":
                result: Any = {"protocol": PROTOCOL, "pytapo": PYTAPO_VERSION}
            elif cmd == "connect":
                result = session.connect(req)
            elif cmd == "select_child":
                result = session.select_child(req)
            elif cmd == "recording_dates":
                result = session.recording_dates(req)
            elif cmd == "list_recordings":
                result = session.list_recordings(req)
            elif cmd == "thumbnails":
                result = session.thumbnails(req)
            elif cmd == "download":
                result = session.download(
                    req, lambda p: send({"event": "download_progress", "id": req_id, **p})
                )
            elif cmd == "ptz_info":
                result = session.ptz_info(req)
            elif cmd == "ptz_move":
                result = session.ptz_move(req)
            elif cmd == "ptz_goto":
                result = session.ptz_goto(req)
            elif cmd == "ptz_save_preset":
                result = session.ptz_save_preset(req)
            elif cmd == "ptz_delete_preset":
                result = session.ptz_delete_preset(req)
            elif cmd == "talk_start":
                result = session.talk_start(req)
            elif cmd == "talk_stop":
                result = session.talk_stop(req, drain=True)
            elif cmd == "sd_info":
                result = session.sd_info(req)
            elif cmd == "privacy_info":
                result = session.privacy_info(req)
            elif cmd == "set_privacy":
                result = session.set_privacy(req)
            elif cmd == "alarm_info":
                result = session.alarm_info(req)
            elif cmd == "set_alarm":
                result = session.set_alarm(req)
            elif cmd == "camera_controls":
                result = session.camera_controls(req)
            elif cmd == "set_camera_control":
                result = session.set_camera_control(req)
            elif cmd == "disconnect":
                result = session.disconnect(req)
            elif cmd == "reboot":
                result = session.reboot(req)
            else:
                raise HelperError("ERR_UNKNOWN_COMMAND", f"Unknown command: {cmd}")
            send({"id": req_id, "ok": True, "result": result})
        except BaseException as exc:  # noqa: BLE001 - every failure must answer
            send(_error_reply(req_id, exc, contexts.get(cmd, CTX_RECORDINGS)))

    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except json.JSONDecodeError:
            send({"id": None, "ok": False, "code": "ERR_PROTOCOL", "message": "Bad JSON line."})
            continue
        cmd = req.get("cmd")
        if cmd == "talk_audio":
            session.talk_audio(req)
        elif cmd == "cancel":
            # Commands are read in order, so this is the download read last.
            print("cancel received", file=sys.stderr)
            session.cancel.set()
            send({"id": req.get("id"), "ok": True, "result": {}})
        elif cmd == "shutdown":
            session.talk_stop({})
            send({"id": req.get("id"), "ok": True, "result": {}})
            break
        elif cmd == "download":
            # Downloads run beside the reader so "cancel" can still arrive.
            cancel = threading.Event()
            session.cancel = cancel
            session.download_wanted.set()
            req["_cancel"] = cancel

            def run_download(req: Dict[str, Any] = req, cancel: threading.Event = cancel) -> None:
                try:
                    run(req)
                finally:
                    if session.cancel is cancel:
                        session.download_wanted.clear()

            threading.Thread(target=run_download, daemon=True).start()
        elif cmd == "thumbnails":
            # Slow (seconds per clip without an image): never hold up the reader.
            threading.Thread(target=run, args=(req,), daemon=True).start()
        else:
            run(req)


if __name__ == "__main__":
    main()
