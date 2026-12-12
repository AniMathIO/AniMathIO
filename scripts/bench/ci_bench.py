#!/usr/bin/env python3
"""CI benchmark suite for AniMathIO 2.x.

Runs inside a virtual X display (scripts/virtual-display.sh) on ubuntu-latest,
drives the editor over its JSON-RPC control socket, runs the CLI export path,
and outputs:
  - <out>/results.json (raw runs + medians + ranges + environment metadata)
  - <out>/summary.md   (Markdown table suitable for GITHUB_STEP_SUMMARY)
"""

from __future__ import annotations

import argparse
import copy
import json
import os
import platform
import re
import signal
import statistics
import subprocess
import sys
import time
import zipfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import control_client  # noqa: E402
import fixtures  # noqa: E402

TICKS_PER_SECOND = fixtures.TICKS_PER_SECOND


def now_ms() -> int:
    return time.time_ns() // 1_000_000


def percentile(values: list[float], p: float) -> float | None:
    if not values:
        return None
    s = sorted(values)
    idx = min(len(s) - 1, round((len(s) - 1) * p))
    return s[idx]


def median_range(values: list[float | None]) -> dict | None:
    nums = [v for v in values if v is not None]
    if not nums:
        return None
    return {
        "median": round(statistics.median(nums), 3),
        "min": round(min(nums), 3),
        "max": round(max(nums), 3),
        "runs": [round(v, 3) for v in nums],
    }


def fmt_mr(stat: dict | None, unit: str = "") -> str:
    if not stat:
        return "n/a"
    suffix = f" {unit}" if unit else ""
    return f"{stat['median']}{suffix} ({stat['min']}–{stat['max']})"


def build_math_heavy(cli: Path, env: dict, out: Path, work: Path) -> Path:
    """Build a 10 s 1080p30 math-heavy fixture with math-3d, 6 LaTeX clips, graph,
    shapes, and many text clips (60 clips total, 20+ simultaneous at every t)."""
    work.mkdir(parents=True, exist_ok=True)
    base = work / "mh-0.amio"
    fixtures._write_amio(base, fixtures._empty_v2(10))
    step_files = [
        ("text", {"source": "Header", "size": "4"}),
        ("latex", {"source": r"\sum_{n=1}^{\infty}\frac{1}{n^2}=\frac{\pi^2}{6}", "size": "4"}),
        ("plot", {"expression": "sin(x)"}),
        ("circle", {"radius": "1.5", "x": "0", "y": "0"}),
    ]
    cur = base
    for idx, (kind, fields) in enumerate(step_files, 1):
        nxt = work / f"mh-{idx}.amio"
        args = ["math-objects", "add", str(cur), "--kind", kind, "-o", str(nxt)]
        for k, v in fields.items():
            args += ["--field", f"{k}={v}"]
        fixtures._cli(cli, env, *args)
        cur = nxt

    tpl = fixtures._read_amio(cur)
    text_clip = next(iter(tpl["tracks"][0]["clips"].values()))
    latex_clip = next(iter(tpl["tracks"][1]["clips"].values()))
    graph_clip = next(iter(tpl["tracks"][2]["clips"].values()))
    shape_clip = next(iter(tpl["tracks"][3]["clips"].values()))
    base_track = {k: copy.deepcopy(v) for k, v in tpl["tracks"][0].items() if k != "clips"}

    project = fixtures._empty_v2(10)
    tracks = []
    cid = 0
    tid = 0

    def next_track(name: str) -> dict:
        nonlocal tid
        tid += 1
        t = copy.deepcopy(base_track)
        t["id"] = tid
        t["name"] = name
        t["clips"] = {}
        return t

    # Track 1: animated math-3d parametric surface + axes + axis labels + vectors
    cid += 1
    m3d_clip = copy.deepcopy(text_clip)
    m3d_clip["id"] = cid
    m3d_clip["link_group"] = None
    m3d_clip["range"] = {"start": 0, "end": 10 * TICKS_PER_SECOND}
    m3d_clip["transform"].update(x=0.68, y=0.52, scale_x=0.55, scale_y=0.55, opacity=1.0)
    m3d_clip["animations"] = []
    m3d_clip["kind"] = {
        "Plugin": {
            "plugin_id": "org.animathio.math-3d",
            "params": {
                "object": "parametric",
                "z_expr": "0.4 sin(u + t) cos(v)",
                "spin": 30.0,
                "phi": 60.0,
                "theta": -45.0,
                "axes": True,
                "axis_labels": True,
                "vectors": "2, 1, 1; 0, -2, 2 #83C167",
                "quality": "standard",
            },
        }
    }
    t1 = next_track("Math 3D")
    t1["clips"][str(cid)] = m3d_clip
    tracks.append(t1)

    # Tracks 2..7: 6 concurrent LaTeX formulas across the full 10 s
    formulas = [
        r"\int_{-\infty}^{\infty} e^{-x^2}\,dx = \sqrt{\pi}",
        r"\sum_{n=1}^{\infty}\frac{1}{n^2}=\frac{\pi^2}{6}",
        r"\nabla \times \mathbf{E} = -\frac{\partial \mathbf{B}}{\partial t}",
        r"f(x) = \sum_{n=0}^{\infty} \frac{f^{(n)}(a)}{n!}(x-a)^n",
        r"e^{i\pi} + 1 = 0",
        r"\oint_C \frac{f(z)}{z-z_0}\,dz = 2\pi i\, f(z_0)",
    ]
    for i, formula in enumerate(formulas):
        cid += 1
        c = copy.deepcopy(latex_clip)
        c["id"] = cid
        c["link_group"] = None
        c["range"] = {"start": 0, "end": 10 * TICKS_PER_SECOND}
        c["transform"].update(x=0.22, y=0.14 + i * 0.14, scale_x=0.8, scale_y=0.8, opacity=1.0)
        c["animations"] = fixtures._fade_in(0.8)
        c["kind"]["Plugin"]["params"]["source"] = formula
        c["kind"]["Plugin"]["params"].pop("_math_object", None)
        tr = next_track(f"LaTeX {i + 1}")
        tr["clips"][str(cid)] = c
        tracks.append(tr)

    # Track 8: graph clip
    cid += 1
    gc = copy.deepcopy(graph_clip)
    gc["id"] = cid
    gc["link_group"] = None
    gc["range"] = {"start": 0, "end": 10 * TICKS_PER_SECOND}
    gc["transform"].update(x=0.68, y=0.22, scale_x=0.35, scale_y=0.35, opacity=0.9)
    gc["animations"] = fixtures._fade_in(0.5)
    t_graph = next_track("Graph")
    t_graph["clips"][str(cid)] = gc
    tracks.append(t_graph)

    # Tracks 9..10: 2 shape clips
    for i in range(2):
        cid += 1
        sc = copy.deepcopy(shape_clip)
        sc["id"] = cid
        sc["link_group"] = None
        sc["range"] = {"start": 0, "end": 10 * TICKS_PER_SECOND}
        sc["transform"].update(x=0.45 + i * 0.08, y=0.8, scale_x=0.3, scale_y=0.3, opacity=0.8)
        sc["animations"] = []
        tr = next_track(f"Shape {i + 1}")
        tr["clips"][str(cid)] = sc
        tracks.append(tr)

    # Tracks 11..20: 10 continuous text clips + 40 staggered text clips (50 text clips total -> 60 elements)
    for row in range(10):
        tr = next_track(f"Annotations {row + 1}")
        # 1 continuous clip? No, non-overlapping on one track: put 1 continuous on rows 0..9?
        # To have 10 continuous + 40 staggered without overlapping, use 10 tracks for continuous
        # and 4 tracks of 10 non-overlapping 1s clips for staggered!
        cid += 1
        tc = copy.deepcopy(text_clip)
        tc["id"] = cid
        tc["link_group"] = None
        tc["range"] = {"start": 0, "end": 10 * TICKS_PER_SECOND}
        tc["transform"].update(x=0.45, y=0.08 + row * 0.08, scale_x=0.6, scale_y=0.6, opacity=0.95)
        tc["animations"] = fixtures._fade_in(0.4)
        tc["kind"]["Plugin"]["params"]["text"] = f"Theorem {row + 1}: harmonic series"
        tc["kind"]["Plugin"]["params"].pop("_math_object", None)
        tr["clips"][str(cid)] = tc
        tracks.append(tr)

    for grp in range(4):
        tr = next_track(f"Timeline Density {grp + 1}")
        for seg in range(10):
            cid += 1
            tc = copy.deepcopy(text_clip)
            tc["id"] = cid
            tc["link_group"] = None
            tc["range"] = {
                "start": seg * TICKS_PER_SECOND,
                "end": (seg + 1) * TICKS_PER_SECOND,
            }
            tc["transform"].update(x=0.82, y=0.12 + grp * 0.12, scale_x=0.5, scale_y=0.5, opacity=0.85)
            tc["animations"] = []
            tc["kind"]["Plugin"]["params"]["text"] = f"Step {grp * 10 + seg + 1}"
            tc["kind"]["Plugin"]["params"].pop("_math_object", None)
            tr["clips"][str(cid)] = tc
        tracks.append(tr)

    project["tracks"] = tracks
    fixtures._write_amio(out, project)
    return out


class EditorSession:
    def __init__(self, editor_bin: Path, plugins: Path, home: Path, runtime: Path, log_path: Path, project: Path | None = None) -> None:
        self.runtime = runtime
        self.log_path = log_path
        self.sock = runtime / "animathio" / "animathio-control.sock"
        self.token = runtime / "animathio" / "animathio-control.token"
        self._clear_control()
        argv = [str(editor_bin), "--control"]
        if project is not None:
            argv.append(str(project))
        env = dict(os.environ)
        env["HOME"] = str(home)
        env["ANIMATHIO_PLUGIN_DIR"] = str(plugins)
        env["XDG_RUNTIME_DIR"] = str(runtime)
        self.log = open(log_path, "ab")
        self.proc = subprocess.Popen(argv, env=env, stdout=self.log, stderr=self.log, start_new_session=True)
        self.conn: control_client.ControlConnection | None = None

    def _log_tail(self) -> str:
        try:
            self.log.flush()
            return self.log_path.read_text(encoding="utf-8", errors="replace")[-1500:]
        except OSError:
            return ""

    def _clear_control(self) -> None:
        for p in (self.sock, self.token):
            try:
                p.unlink()
            except FileNotFoundError:
                pass
            try:
                p.parent.rmdir()
            except OSError:
                pass

    def connect(self, timeout_s: float = 120.0) -> control_client.ControlConnection:
        deadline = time.monotonic() + timeout_s
        last_err: Exception | None = None
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError(f"animathio exited early with code {self.proc.returncode}:\n{self._log_tail()}")
            try:
                self.conn = control_client.ControlConnection(str(self.sock), str(self.token))
                return self.conn
            except (FileNotFoundError, ConnectionRefusedError, ConnectionError, PermissionError) as err:
                last_err = err
                time.sleep(0.01)
        raise TimeoutError(f"control socket never came up ({last_err}):\n{self._log_tail()}")

    def close(self) -> None:
        try:
            if self.proc.poll() is None:
                os.killpg(self.proc.pid, signal.SIGTERM)
                for _ in range(50):
                    if self.proc.poll() is not None:
                        break
                    time.sleep(0.1)
                if self.proc.poll() is None:
                    os.killpg(self.proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        finally:
            self.log.close()


def wait_project_and_ui(sess: EditorSession, conn: control_client.ControlConnection, min_clips: int = 0, timeout_s: float = 120.0) -> tuple[dict, float, dict]:
    """Poll until project.get reports min_clips and UI has rendered, returning
    (project_state, automation_ready_timestamp, status)."""
    deadline = time.monotonic() + timeout_s
    auto_at: float | None = None
    last_err: Exception | None = None
    while time.monotonic() < deadline:
        if sess.proc.poll() is not None:
            raise RuntimeError(f"animathio exited ({sess.proc.returncode}):\n{sess._log_tail()}")
        try:
            state = conn.call("project.get", None, timeout=30.0)
            if auto_at is None:
                auto_at = time.perf_counter()
            if control_client.clip_count(state) >= min_clips:
                status = conn.call("render.status", None, timeout=30.0)
                if min_clips == 0:
                    if status["ui_renders"] >= 1:
                        return state, auto_at, status
                else:
                    if status["presented_generation"] >= 1:
                        return state, auto_at, status
        except Exception as err:
            last_err = err
        time.sleep(0.01)
    raise TimeoutError(f"timed out waiting for usable window ({last_err}):\n{sess._log_tail()}")


def measure_cold_start(editor_bin: Path, plugins: Path, home: Path, runtime_base: Path, log_path: Path, run_idx: int) -> dict:
    runtime = runtime_base / f"xdg-cold-{run_idx}-{os.getpid()}"
    runtime.mkdir(mode=0o700, parents=True, exist_ok=True)
    t0 = time.perf_counter()
    sess = EditorSession(editor_bin, plugins, home, runtime, log_path)
    try:
        conn = sess.connect()
        _, auto_t, status = wait_project_and_ui(sess, conn, min_clips=0)
        usable_t = time.perf_counter()
        return {
            "run": run_idx,
            "automation_ready_s": round(auto_t - t0, 4),
            "usable_window_s": round(usable_t - t0, 4),
            "backend": status["backend"],
            "ui_renders": status["ui_renders"],
        }
    finally:
        sess.close()


def measure_project_load(editor_bin: Path, plugins: Path, home: Path, runtime_base: Path, log_path: Path, project: Path, expected_clips: int, run_idx: int) -> dict:
    runtime = runtime_base / f"xdg-load-{project.stem}-{run_idx}-{os.getpid()}"
    runtime.mkdir(mode=0o700, parents=True, exist_ok=True)
    t0 = time.perf_counter()
    sess = EditorSession(editor_bin, plugins, home, runtime, log_path, project=project)
    try:
        conn = sess.connect()
        state, _, status = wait_project_and_ui(sess, conn, min_clips=expected_clips)
        launch_load_s = time.perf_counter() - t0

        # Also measure in-session project.open -> frame presented.
        open_t0 = time.perf_counter()
        conn.call("project.open", {"path": str(project)}, timeout=60.0)
        open_status = conn.call("render.wait_presented", {"timeout_ms": 60000}, timeout=65.0)
        open_load_s = time.perf_counter() - open_t0
        return {
            "run": run_idx,
            "clips": control_client.clip_count(state),
            "launch_load_s": round(launch_load_s, 4),
            "open_load_s": round(open_load_s, 4),
            "backend": open_status["backend"],
            "first_frame_render_ms": round(status["last_render_ms"] or 0.0, 3),
        }
    finally:
        sess.close()


def measure_playback_scrub_inspector(
    editor_bin: Path,
    plugins: Path,
    home: Path,
    runtime_base: Path,
    log_path: Path,
    math_heavy: Path,
    run_idx: int,
) -> tuple[dict, dict, dict]:
    runtime = runtime_base / f"xdg-interactive-{run_idx}-{os.getpid()}"
    runtime.mkdir(mode=0o700, parents=True, exist_ok=True)
    sess = EditorSession(editor_bin, plugins, home, runtime, log_path, project=math_heavy)
    try:
        conn = sess.connect()
        state, _, status = wait_project_and_ui(sess, conn, min_clips=60)
        max_ticks = control_client.duration_ticks(state) or (10 * TICKS_PER_SECOND)
        backend = status["backend"]

        # 1. Playback over 5 seconds
        conn.call("playback.seek", {"time": 0}, timeout=30.0)
        conn.call("render.wait_presented", {"timeout_ms": 60000}, timeout=65.0)
        conn.call("playback.play", None, timeout=30.0)
        time.sleep(5.0)
        conn.call("playback.pause", None, timeout=30.0)
        # Brief settle so render.status reflects paused state cleanly.
        time.sleep(0.05)
        pb_status = conn.call("render.status", None, timeout=30.0)
        pb = pb_status["playback"] or {}
        intervals = pb.get("frame_intervals_ms", [])
        renders = pb.get("render_times_ms", [])
        ui_frames = pb.get("ui_frame_times_ms", [])
        req = pb.get("requested_frames", 0)
        pres = pb.get("presented_frames", 0)
        dropped = pb.get("dropped_frames", 0)
        playback_row = {
            "run": run_idx,
            "backend": backend,
            "elapsed_ms": round(pb.get("elapsed_ms", 0.0), 2),
            "requested_frames": req,
            "worker_completed_frames": pb.get("worker_completed_frames", 0),
            "presented_frames": pres,
            "dropped_frames": dropped,
            "dropped_pct": round((dropped * 100.0 / req) if req else 0.0, 2),
            "frame_interval_p50_ms": round(percentile(intervals, 0.50), 3) if intervals else None,
            "frame_interval_p95_ms": round(percentile(intervals, 0.95), 3) if intervals else None,
            "render_p50_ms": round(percentile(renders, 0.50), 3) if renders else None,
            "render_p95_ms": round(percentile(renders, 0.95), 3) if renders else None,
            "ui_frame_p50_ms": round(percentile(ui_frames, 0.50), 3) if ui_frames else None,
            "ui_frame_p95_ms": round(percentile(ui_frames, 0.95), 3) if ui_frames else None,
        }

        # Ensure any in-flight render settles before scrubbing.
        conn.call("playback.seek", {"time": 0}, timeout=30.0)
        conn.call("render.wait_presented", {"timeout_ms": 60000}, timeout=65.0)

        # 2. Scrubbing: 30 deterministic seeks across [0, max_ticks), waiting for presentation.
        seed = 12345 + run_idx
        scrub_wall_ms: list[float] = []
        scrub_present_ms: list[float] = []
        scrub_render_ms: list[float] = []
        frame_step = TICKS_PER_SECOND // 30
        total_frames = max(1, max_ticks // frame_step)
        for _ in range(30):
            seed = (seed * 1103515245 + 12345) % (1 << 32)
            target_tick = ((seed % total_frames) * frame_step) % max_ticks
            t0 = time.perf_counter()
            conn.call("playback.seek", {"time": target_tick}, timeout=30.0)
            st = conn.call("render.wait_presented", {"timeout_ms": 60000}, timeout=65.0)
            scrub_wall_ms.append((time.perf_counter() - t0) * 1000.0)
            if st.get("last_present_ms") is not None:
                scrub_present_ms.append(st["last_present_ms"])
            if st.get("last_render_ms") is not None:
                scrub_render_ms.append(st["last_render_ms"])

        scrub_row = {
            "run": run_idx,
            "backend": backend,
            "seeks": len(scrub_wall_ms),
            "p50_ms": round(percentile(scrub_wall_ms, 0.50) or 0.0, 3),
            "p95_ms": round(percentile(scrub_wall_ms, 0.95) or 0.0, 3),
            "max_ms": round(max(scrub_wall_ms), 3),
            "internal_present_p50_ms": round(percentile(scrub_present_ms, 0.50) or 0.0, 3),
            "internal_render_p50_ms": round(percentile(scrub_render_ms, 0.50) or 0.0, 3),
        }

        # 3. Inspector input: select the math-3d clip (id 1) so the inspector populates its 34 fields,
        #    then commit 15 SetTransform edits (changing x and opacity, NOT rotation).
        first_track = state["project"]["tracks"][0]
        first_clip_id = int(next(iter(first_track["clips"].keys())))
        base_transform = dict(first_track["clips"][str(first_clip_id)]["transform"])
        conn.call("selection.set", {"clips": [first_clip_id], "primary": first_clip_id}, timeout=30.0)
        # Seek to t=0 so the selected clip is active at the playhead and let UI settle.
        conn.call("playback.seek", {"time": TICKS_PER_SECOND}, timeout=30.0)
        conn.call("render.wait_presented", {"timeout_ms": 60000}, timeout=65.0)

        insp_wall_ms: list[float] = []
        insp_present_ms: list[float] = []
        insp_render_ms: list[float] = []
        for i in range(15):
            tform = dict(base_transform)
            tform["x"] = 0.50 + 0.01 * i
            tform["opacity"] = 0.70 + 0.015 * i
            t0 = time.perf_counter()
            conn.call(
                "command.apply",
                {"command": {"SetTransform": {"id": first_clip_id, "transform": tform}}},
                timeout=30.0,
            )
            st = conn.call("render.wait_presented", {"timeout_ms": 60000}, timeout=65.0)
            insp_wall_ms.append((time.perf_counter() - t0) * 1000.0)
            if st.get("last_present_ms") is not None:
                insp_present_ms.append(st["last_present_ms"])
            if st.get("last_render_ms") is not None:
                insp_render_ms.append(st["last_render_ms"])

        inspector_row = {
            "run": run_idx,
            "backend": backend,
            "edits": len(insp_wall_ms),
            "p50_ms": round(percentile(insp_wall_ms, 0.50) or 0.0, 3),
            "p95_ms": round(percentile(insp_wall_ms, 0.95) or 0.0, 3),
            "max_ms": round(max(insp_wall_ms), 3),
            "internal_present_p50_ms": round(percentile(insp_present_ms, 0.50) or 0.0, 3),
            "internal_render_p50_ms": round(percentile(insp_render_ms, 0.50) or 0.0, 3),
        }

        return playback_row, scrub_row, inspector_row
    finally:
        sess.close()


def validate_mp4(path: Path, seconds: int) -> dict:
    res = subprocess.run(
        [
            "ffprobe",
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name,width,height,r_frame_rate,nb_frames:format=duration",
            "-of",
            "json",
            str(path),
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    probe = json.loads(res.stdout)
    video = next(s for s in probe["streams"] if s.get("width"))
    if (video["codec_name"], video["width"], video["height"], video["r_frame_rate"]) != ("h264", 1920, 1080, "30/1"):
        raise RuntimeError(f"unexpected export: {probe}")
    if abs(float(probe["format"]["duration"]) - seconds) > 0.2:
        raise RuntimeError(f"wrong export duration: {probe}")
    return probe


def validate_webm(path: Path, seconds: int) -> dict:
    res = subprocess.run(
        [
            "ffprobe",
            "-v",
            "error",
            "-count_frames",
            "-show_entries",
            "stream=codec_name,codec_type,width,height,r_frame_rate,nb_read_frames:format=duration",
            "-of",
            "json",
            str(path),
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    probe = json.loads(res.stdout)
    video = next(s for s in probe["streams"] if s.get("codec_type") == "video")
    audio = next(s for s in probe["streams"] if s.get("codec_type") == "audio")
    if (video["codec_name"], video["width"], video["height"], video["r_frame_rate"]) != ("vp9", 1920, 1080, "30/1"):
        raise RuntimeError(f"unexpected webm video: {probe}")
    if audio["codec_name"] != "opus":
        raise RuntimeError(f"unexpected webm audio: {probe}")
    if abs(float(probe["format"]["duration"]) - seconds) > 0.2:
        raise RuntimeError(f"wrong webm export duration: {probe}")
    return probe


def measure_export(cli: Path, plugins: Path, home: Path, project: Path, out_file: Path, run_idx: int, fmt: str = "mp4") -> dict:
    env = dict(os.environ)
    env["HOME"] = str(home)
    env["ANIMATHIO_PLUGIN_DIR"] = str(plugins)
    env["ANIMATHIO_EXPORT_TIMING"] = "1"
    env.pop("DISPLAY", None)
    t0 = time.perf_counter()
    res = subprocess.run(
        [str(cli), "export", str(project), "-o", str(out_file), "--overwrite", "--bench"],
        env=env,
        capture_output=True,
        text=True,
        timeout=600,
    )
    elapsed_s = time.perf_counter() - t0
    if res.returncode != 0:
        raise RuntimeError(f"export failed ({res.returncode}):\n{res.stderr[-2000:]}")
    if fmt == "webm":
        validate_webm(out_file, 10)
    else:
        validate_mp4(out_file, 10)
    stages = {}
    for line in res.stderr.splitlines():
        m = re.match(r"^export timing (.+?): ([0-9.]+)s$", line.strip())
        if m:
            stages[m.group(1)] = float(m.group(2))
    return {
        "run": run_idx,
        "format": fmt,
        "export_seconds": round(elapsed_s, 3),
        "output_bytes": out_file.stat().st_size,
        "stages_s": stages,
    }


def machine_info() -> dict:
    cpu = ""
    try:
        for line in open("/proc/cpuinfo", encoding="utf-8"):
            if line.startswith("model name"):
                cpu = line.split(":", 1)[1].strip()
                break
    except OSError:
        pass
    mem_gib = 0.0
    try:
        mem_kib = int(next(l.split()[1] for l in open("/proc/meminfo", encoding="utf-8") if l.startswith("MemTotal")))
        mem_gib = round(mem_kib / 1024 / 1024, 1)
    except (OSError, StopIteration):
        pass
    return {
        "cpu": cpu,
        "cores": os.cpu_count() or 1,
        "memory_gib": mem_gib,
        "kernel": platform.release(),
        "os": platform.system(),
        "display": os.environ.get("DISPLAY", "unknown"),
        "note": "Xvfb headless virtual display; CI runners render in software (lavapipe/llvmpipe/CPU), not hardware GPU.",
    }


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", required=True, type=Path)
    ap.add_argument("--bin", required=True, type=Path, help="Directory with animathio and animathio-cli")
    ap.add_argument("--plugins", required=True, type=Path)
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--export-only", action="store_true")
    args = ap.parse_args()

    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=True)
    logs = out / "logs"
    logs.mkdir(exist_ok=True)
    fix_dir = out / "fixtures"
    exp_dir = out / "exports"
    exp_dir.mkdir(exist_ok=True)
    home = out / "home"
    home.mkdir(mode=0o700, exist_ok=True)
    runtime_base = Path(f"/tmp/amio-ci-bench-{os.getpid()}")
    runtime_base.mkdir(mode=0o700, exist_ok=True)

    editor_bin = (args.bin / "animathio").resolve()
    cli_bin = (args.bin / "animathio-cli").resolve()
    plugins = args.plugins.resolve()

    env = dict(os.environ, HOME=str(home), ANIMATHIO_PLUGIN_DIR=str(plugins))
    work = out / "work"
    print("[ci_bench] building fixtures...", flush=True)
    scene10 = fixtures.build_v2_scene(cli_bin, env, fix_dir / "scene-10.amio", 10, work)
    medium = fixtures.build_v2_medium(cli_bin, env, fix_dir / "medium.amio", work)
    math_heavy = build_math_heavy(cli_bin, env, fix_dir / "math-heavy.amio", work)

    print("[ci_bench] warming plugin compile cache...", flush=True)
    subprocess.run(
        [str(cli_bin), "export", str(scene10), "-o", str(exp_dir / "warmup.mp4"), "--overwrite"],
        env=env,
        check=True,
        capture_output=True,
    )
    if not args.export_only:
        warm_rt = runtime_base / "xdg-warm"
        warm_rt.mkdir(mode=0o700, exist_ok=True)
        warm_sess = EditorSession(editor_bin, plugins, home, warm_rt, logs / "warmup-gui.log", project=math_heavy)
        try:
            conn = warm_sess.connect()
            wait_project_and_ui(warm_sess, conn, min_clips=60)
        finally:
            warm_sess.close()

    cold_runs = []
    load10_runs = []
    load60_runs = []
    playback_runs = []
    scrub_runs = []
    inspector_runs = []
    export_runs = []
    export_webm_runs = []

    for idx in range(1, args.runs + 1):
        print(f"[ci_bench] === run {idx}/{args.runs} ===", flush=True)
        if not args.export_only:
            cold_runs.append(measure_cold_start(editor_bin, plugins, home, runtime_base, logs / f"cold-{idx}.log", idx))
            load10_runs.append(measure_project_load(editor_bin, plugins, home, runtime_base, logs / f"load10-{idx}.log", scene10, 5, idx))
            load60_runs.append(measure_project_load(editor_bin, plugins, home, runtime_base, logs / f"load60-{idx}.log", medium, 60, idx))
            pb_row, sc_row, in_row = measure_playback_scrub_inspector(
                editor_bin, plugins, home, runtime_base, logs / f"interactive-{idx}.log", math_heavy, idx
            )
            playback_runs.append(pb_row)
            scrub_runs.append(sc_row)
            inspector_runs.append(in_row)
        export_runs.append(measure_export(cli_bin, plugins, home, scene10, exp_dir / f"export-10-run{idx}.mp4", idx, fmt="mp4"))
        export_webm_runs.append(measure_export(cli_bin, plugins, home, scene10, exp_dir / f"export-10-run{idx}.webm", idx, fmt="webm"))

    backends = sorted({r["backend"] for r in load10_runs + playback_runs}) if not args.export_only else ["headless-cli"]
    summary_stats = {
        "cold_start_usable_s": median_range([r["usable_window_s"] for r in cold_runs]),
        "cold_start_automation_s": median_range([r["automation_ready_s"] for r in cold_runs]),
        "load_10_launch_s": median_range([r["launch_load_s"] for r in load10_runs]),
        "load_10_open_s": median_range([r["open_load_s"] for r in load10_runs]),
        "load_60_launch_s": median_range([r["launch_load_s"] for r in load60_runs]),
        "load_60_open_s": median_range([r["open_load_s"] for r in load60_runs]),
        "playback_interval_p50_ms": median_range([r["frame_interval_p50_ms"] for r in playback_runs]),
        "playback_interval_p95_ms": median_range([r["frame_interval_p95_ms"] for r in playback_runs]),
        "playback_render_p50_ms": median_range([r["render_p50_ms"] for r in playback_runs]),
        "playback_render_p95_ms": median_range([r["render_p95_ms"] for r in playback_runs]),
        "playback_ui_frame_p50_ms": median_range([r["ui_frame_p50_ms"] for r in playback_runs]),
        "playback_dropped_frames": median_range([float(r["dropped_frames"]) for r in playback_runs]),
        "playback_dropped_pct": median_range([r["dropped_pct"] for r in playback_runs]),
        "playback_presented_frames": median_range([float(r["presented_frames"]) for r in playback_runs]),
        "scrub_p50_ms": median_range([r["p50_ms"] for r in scrub_runs]),
        "scrub_p95_ms": median_range([r["p95_ms"] for r in scrub_runs]),
        "scrub_max_ms": median_range([r["max_ms"] for r in scrub_runs]),
        "inspector_p50_ms": median_range([r["p50_ms"] for r in inspector_runs]),
        "inspector_p95_ms": median_range([r["p95_ms"] for r in inspector_runs]),
        "inspector_max_ms": median_range([r["max_ms"] for r in inspector_runs]),
        "export_10_s": median_range([r["export_seconds"] for r in export_runs]),
        "export_10_webm_s": median_range([r["export_seconds"] for r in export_webm_runs]),
        "export_10_webm_bytes": median_range([float(r["output_bytes"]) for r in export_webm_runs]),
    }
    webm_stage_names = sorted({k for r in export_webm_runs for k in r["stages_s"]})
    webm_stages_summary = {
        k: median_range([r["stages_s"].get(k) for r in export_webm_runs])
        for k in webm_stage_names
    }
    mp4_stage_names = sorted({k for r in export_runs for k in r["stages_s"]})
    mp4_stages_summary = {
        k: median_range([r["stages_s"].get(k) for r in export_runs])
        for k in mp4_stage_names
    }

    git_sha = os.environ.get("GITHUB_SHA") or subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    results = {
        "git_sha": git_sha,
        "runs": args.runs,
        "backends_observed": backends,
        "machine": machine_info(),
        "summary": summary_stats,
        "webm_stages": webm_stages_summary,
        "mp4_stages": mp4_stages_summary,
        "raw": {
            "cold_start": cold_runs,
            "project_load_10": load10_runs,
            "project_load_60": load60_runs,
            "playback": playback_runs,
            "scrubbing": scrub_runs,
            "inspector_input": inspector_runs,
            "export_10": export_runs,
            "export_10_webm": export_webm_runs,
        },
    }
    (out / "results.json").write_text(json.dumps(results, indent=2), encoding="utf-8")

    m = results["machine"]
    lines = [
        f"# AniMathIO CI Benchmark Results ({args.runs} runs, medians with min–max)",
        "",
        f"- **Commit:** `{git_sha[:12]}`",
        f"- **Runner:** {m['cpu']} ({m['cores']} vCPUs, {m['memory_gib']} GiB RAM, {m['os']} {m['kernel']})",
        f"- **Display / Renderer:** Xvfb (`{m['display']}`), active backend(s): `{', '.join(backends)}` — **software rendering (lavapipe/llvmpipe/CPU)**, audio disabled (`ANIMATHIO_AUDIO=none`)",
        "",
        "| Area | Metric | Median (min–max) |",
        "| --- | --- | --- |",
        f"| Startup | Cold start to usable window | {fmt_mr(summary_stats['cold_start_usable_s'], 's')} |",
        f"| Startup | Cold start to automation reply | {fmt_mr(summary_stats['cold_start_automation_s'], 's')} |",
        f"| Project load | 10 s fixture (launch → presented) | {fmt_mr(summary_stats['load_10_launch_s'], 's')} |",
        f"| Project load | 10 s fixture (`project.open` → presented) | {fmt_mr(summary_stats['load_10_open_s'], 's')} |",
        f"| Project load | 60-element fixture (launch → presented) | {fmt_mr(summary_stats['load_60_launch_s'], 's')} |",
        f"| Project load | 60-element fixture (`project.open` → presented) | {fmt_mr(summary_stats['load_60_open_s'], 's')} |",
        f"| Playback (5 s math-heavy) | Presented frame interval p50 | {fmt_mr(summary_stats['playback_interval_p50_ms'], 'ms')} |",
        f"| Playback (5 s math-heavy) | Presented frame interval p95 | {fmt_mr(summary_stats['playback_interval_p95_ms'], 'ms')} |",
        f"| Playback (5 s math-heavy) | Worker render time p50 | {fmt_mr(summary_stats['playback_render_p50_ms'], 'ms')} |",
        f"| Playback (5 s math-heavy) | Worker render time p95 | {fmt_mr(summary_stats['playback_render_p95_ms'], 'ms')} |",
        f"| Playback (5 s math-heavy) | Dropped frames | {fmt_mr(summary_stats['playback_dropped_frames'])} ({fmt_mr(summary_stats['playback_dropped_pct'], '%')}) |",
        f"| Playback (5 s math-heavy) | Presented frames (5 s @ 30 fps) | {fmt_mr(summary_stats['playback_presented_frames'])} |",
        f"| Scrubbing (30 seeks) | Seek → presented p50 | {fmt_mr(summary_stats['scrub_p50_ms'], 'ms')} |",
        f"| Scrubbing (30 seeks) | Seek → presented p95 | {fmt_mr(summary_stats['scrub_p95_ms'], 'ms')} |",
        f"| Inspector input (15 edits) | Edit → presented p50 | {fmt_mr(summary_stats['inspector_p50_ms'], 'ms')} |",
        f"| Inspector input (15 edits) | Edit → presented p95 | {fmt_mr(summary_stats['inspector_p95_ms'], 'ms')} |",
        f"| Export (10 s 1080p30) | Wall time (MP4) | {fmt_mr(summary_stats['export_10_s'], 's')} |",
        f"| Export (10 s 1080p30) | Wall time (WebM) | {fmt_mr(summary_stats['export_10_webm_s'], 's')} |",
        f"| Export (10 s 1080p30) | Output size (WebM) | {fmt_mr(summary_stats['export_10_webm_bytes'], 'B')} |",
        "",
        "## WebM Export Stage Timings",
        "",
        "| Stage | Median (min–max) |",
        "| --- | --- |",
        *[f"| `{k}` | {fmt_mr(v, 's')} |" for k, v in webm_stages_summary.items()],
        "",
        "## MP4 Export Stage Timings",
        "",
        "| Stage | Median (min–max) |",
        "| --- | --- |",
        *[f"| `{k}` | {fmt_mr(v, 's')} |" for k, v in mp4_stages_summary.items()],
        "",
    ]
    summary_text = "\n".join(lines)
    (out / "summary.md").write_text(summary_text, encoding="utf-8")
    print(summary_text, flush=True)


if __name__ == "__main__":
    main()
