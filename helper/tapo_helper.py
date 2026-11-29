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


class Session:
    def __init__(self) -> None:
        self.tapo: Optional[Tapo] = None
        self.time_correction = 0
        self.ptz: Dict[str, Any] = {"pan_tilt": False, "presets": False}
        self.two_way_audio = False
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

    # -- commands -----------------------------------------------------------
    def connect(self, req: Dict[str, Any]) -> Dict[str, Any]:
        host = str(req.get("host", "")).strip()
        username = str(req.get("username", "")).strip()
        password = str(req.get("password", ""))
        cloud = str(req.get("cloud_password") or "")
        prefer = str(req.get("prefer") or "")
        if not host or not username or not password:
            raise HelperError("ERR_INPUT", "Camera IP, username and password are required.")

        self.tapo = None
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

            self.tapo = tapo
            self.ptz = {"pan_tilt": False, "presets": False}
            self.two_way_audio = self._detect_two_way_audio(tapo)
            try:
                self.time_correction = int(tapo.getTimeCorrection() or 0)
            except Exception:
                self.time_correction = 0
            basic = (info or {}).get("device_info", {}).get("basic_info", {}) if isinstance(info, dict) else {}
            return {
                "login": attempt["method"],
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

            async def fetch() -> None:
                session = tapo.getMediaSession(StreamType.Download)
                session.set_window_size(50)
                async with session:
                    for seq, start in enumerate(missing, start=1):
                        if self.download_wanted.is_set():
                            print("thumbnails stopped for a download", file=sys.stderr)
                            return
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
                    asyncio.run(self._download(tapo, requests, end - start, writer, progress, cancel, name))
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

    async def _download(self, tapo, requests, total, writer, progress, cancel, name) -> None:
        began = time.monotonic()
        for req in requests:
            method = next(iter(req["params"]))
            last_report = 0.0
            session = tapo.getMediaSession(StreamType.Download)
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
            try:
                raw_presets = tapo.executeFunction("getPresetConfig", {"preset": {"name": ["preset"]}})
                found = tapo.processPresetsResponse(raw_presets) or {}
                tapo.presets = found
                listed = [{"id": str(k), "name": str(v)} for k, v in found.items()]
                if how == "none":
                    pan_tilt = presets = True
                    how = "saved positions list"
            except Exception as exc:
                print(f"saved positions unavailable: {exc}", file=sys.stderr)

        print(f"pan/tilt: {pan_tilt} (found by {how})", file=sys.stderr)
        self.ptz = {"pan_tilt": pan_tilt, "presets": presets}
        return {"panTilt": pan_tilt, "presets": listed, "detectedBy": how}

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
            elif cmd == "talk_start":
                result = session.talk_start(req)
            elif cmd == "talk_stop":
                result = session.talk_stop(req, drain=True)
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
