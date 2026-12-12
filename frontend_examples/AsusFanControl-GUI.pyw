#!/usr/bin/env python3
r"""
AsusFanControl-daemon Desktop GUI Reference Client (Python 3 + Tkinter)

A single-file, zero-dependency graphical frontend demonstrating how to
control and monitor AsusFanControl-daemon over its Windows named pipe
using only Python's standard library.

1. Transport & Framing Specification
- Pipe Path : \\.\pipe\AsusFanControl
- Transport : Full-duplex byte stream (Windows named pipe), UTF-8 (no BOM)
- Framing   : One compact JSON object per line terminated by '\n' (0x0A).
              Flush immediately after writing each request.
              Receivers accept '\n' or '\r\n' and cap frames at 65536 bytes.

2. Protocol Commands Used
Command 1: set_fan_speeds
  Triggered on startup (sends percent=0 so fan state matches the unchecked UI),
  when `Turn on` is unchecked (sends percent=0 for auto mode),
  when `Turn on` is checked, or on mouse release of the speed slider.
  Values 1..=39 are refused (allowed values: 0 or 40..=100).
  - Request : {"type":"set_fan_speeds","percent":85}\n
  - Response: {"type":"ok"}\n

Command 2: get_fan_speeds
  Triggered on startup and when clicking the RPM manual refresh button.
  - Request : {"type":"get_fan_speeds"}\n
  - Response: {"type":"fan_speeds","rpms":[4045]}\n

Command 3: get_cpu_temp
  Triggered on startup and when clicking the CPU temp manual refresh button.
  - Request : {"type":"get_cpu_temp"}\n
  - Response: {"type":"cpu_temp","temp":55}\n
"""

import errno
import json
import math
import os
import sys
import tkinter as tk
from tkinter import messagebox
from typing import Any, Callable

# ----------------------------------------------------------------------
# Wire Protocol Constants & Exceptions
# ----------------------------------------------------------------------

DEFAULT_PIPE_PATH = r"\\.\pipe\AsusFanControl"
MAX_FRAME_SIZE = 65536


class ProtocolError(Exception):
    """Raised when transport framing or JSON response validation fails."""


# ----------------------------------------------------------------------
# Layer 1: Named Pipe NDJSON Transport
# ----------------------------------------------------------------------

def encode_frame(payload: dict[str, Any]) -> bytes:
    """Serialize a request dictionary into a compact UTF-8 NDJSON frame."""
    body = json.dumps(payload, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    frame = body + b"\n"
    if len(frame) > MAX_FRAME_SIZE:
        raise ProtocolError(
            f"MessageTooLarge: request is {len(frame)} bytes (max {MAX_FRAME_SIZE})"
        )
    return frame


def read_frame(stream: Any) -> dict[str, Any]:
    """Read and validate a single newline-delimited JSON response frame."""
    raw_line = stream.readline(MAX_FRAME_SIZE + 1)
    if len(raw_line) == 0:
        raise ProtocolError("UnexpectedEof: pipe closed at frame boundary")
    if len(raw_line) > MAX_FRAME_SIZE or (
        len(raw_line) == MAX_FRAME_SIZE and not raw_line.endswith(b"\n")
    ):
        raise ProtocolError(
            f"MessageTooLarge: response exceeded {MAX_FRAME_SIZE} bytes"
        )
    if not raw_line.endswith(b"\n"):
        raise ProtocolError("UnexpectedEof: stream closed before trailing newline")

    # Strip '\n' (0x0A) and optional immediately preceding '\r' (0x0D)
    line = raw_line[:-1]
    if line.endswith(b"\r"):
        line = line[:-1]
    if len(line) == 0:
        raise ProtocolError("Json: received empty line")

    try:
        text = line.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise ProtocolError(f"Json: invalid UTF-8 in response ({exc})") from exc

    try:
        parsed = json.loads(text)
    except json.JSONDecodeError as exc:
        raise ProtocolError(f"Json: malformed JSON ({exc})") from exc

    if not isinstance(parsed, dict) or not isinstance(parsed.get("type"), str):
        raise ProtocolError("Json: response must be an object with a string 'type'")
    return parsed


def send_request(pipe_path: str, payload: dict[str, Any]) -> dict[str, Any]:
    """Open the Windows named pipe, send one request frame, and return the reply."""
    if os.name != "nt":
        raise OSError(f"Named pipes require Windows (detected os.name={os.name!r})")

    frame = encode_frame(payload)
    with open(pipe_path, "r+b", buffering=0) as pipe:
        view = memoryview(frame)
        written = 0
        while written < len(view):
            written += pipe.write(view[written:])
        pipe.flush()
        return read_frame(pipe)


# ----------------------------------------------------------------------
# Layer 2: Daemon Client Methods
# ----------------------------------------------------------------------

class AsusFanClient:
    """Stateless request/response wrapper for AsusFanControl-daemon."""

    def __init__(self, pipe_path: str = DEFAULT_PIPE_PATH) -> None:
        self.pipe_path = pipe_path

    def _call(self, payload: dict[str, Any], expected_type: str) -> dict[str, Any]:
        response = send_request(self.pipe_path, payload)
        msg_type = response["type"]

        if msg_type == "error":
            code = response.get("code")
            message = response.get("message")
            if not isinstance(code, str) or not isinstance(message, str):
                raise ProtocolError("Json: malformed error response fields")
            raise RuntimeError(f"Daemon error [{code}]: {message}")

        if msg_type != expected_type:
            raise ProtocolError(
                f"Json: unexpected response '{msg_type}' (expected '{expected_type}')"
            )
        return response

    def set_fan_speeds(self, percent: int) -> None:
        """Set target speed percentage (0 or 40..=100) across all managed fans."""
        if type(percent) is not int or not (percent == 0 or 40 <= percent <= 100):
            raise ValueError(
                f"percent between 1 and 39 is refused; allowed: 0 or 40..=100 (got {percent!r})"
            )
        self._call({"type": "set_fan_speeds", "percent": percent}, "ok")

    def get_fan_speeds(self) -> list[int]:
        """Query current rotational speeds (RPM) for all managed fans."""
        response = self._call({"type": "get_fan_speeds"}, "fan_speeds")
        rpms = response.get("rpms")
        if not isinstance(rpms, list) or any(type(v) is not int for v in rpms):
            raise ProtocolError("Json: invalid 'rpms' array in fan_speeds response")
        return rpms

    def get_cpu_temp(self) -> int:
        """Query current CPU temperature in degrees Celsius."""
        response = self._call({"type": "get_cpu_temp"}, "cpu_temp")
        temp = response.get("temp")
        if type(temp) is not int or temp < 0:
            raise ProtocolError("Json: invalid 'temp' in cpu_temp response")
        return temp


# ----------------------------------------------------------------------
# Layer 3: Custom Windows Trackbar & Refresh Button Widgets
# ----------------------------------------------------------------------

class WindowsTrackbar(tk.Canvas):
    """
    Windows-styled horizontal slider with a pointed blue pentagon thumb
    and bottom tick marks. Refuses values in 1..39 (allowing 0 and 40..100),
    fires `on_change` continuously during drags, and fires `on_release`
    only when the mouse button (or key) is released.
    """

    PAD_X = 10
    TRACK_Y = 10
    TRACK_H = 4
    TICK_TOP = 19
    TICK_BOTTOM = 23

    def __init__(
        self,
        master: tk.Misc,
        min_val: int = 0,
        max_val: int = 100,
        min_active_val: int = 40,
        initial_val: int = 50,
        width: int = 340,
        height: int = 28,
        bg: str = "#F0F0F0",
        on_change: Callable[[int], None] | None = None,
        on_release: Callable[[int], None] | None = None,
        on_refused: Callable[[int], None] | None = None,
    ) -> None:
        super().__init__(
            master,
            width=width,
            height=height,
            bg=bg,
            highlightthickness=0,
            bd=0,
            takefocus=True,
        )
        self.min_val = min_val
        self.max_val = max_val
        self.min_active_val = min_active_val
        self._value = initial_val if self.is_allowed(initial_val) else min_active_val
        self._enabled = False
        self._hovered = False
        self._dragging = False
        self.on_change = on_change
        self.on_release = on_release
        self.on_refused = on_refused

        self.bind("<Configure>", lambda _e: self._redraw())
        self.bind("<Enter>", self._on_enter)
        self.bind("<Leave>", self._on_leave)
        self.bind("<ButtonPress-1>", self._on_press)
        self.bind("<B1-Motion>", self._on_drag)
        self.bind("<ButtonRelease-1>", self._on_mouse_release)
        self.bind("<Left>", lambda _e: self._nudge(-1))
        self.bind("<Right>", lambda _e: self._nudge(1))
        self.bind("<KeyRelease-Left>", self._on_key_release)
        self.bind("<KeyRelease-Right>", self._on_key_release)

        self._redraw()

    @property
    def value(self) -> int:
        return self._value

    def is_allowed(self, val: int) -> bool:
        """Allow 0 (auto) and min_active_val..=max_val; refuse 1..39."""
        return val == self.min_val or (self.min_active_val <= val <= self.max_val)

    def set_value(self, val: int, notify_change: bool = False) -> bool:
        clamped = max(self.min_val, min(self.max_val, int(round(val))))
        if not self.is_allowed(clamped):
            if notify_change and self.on_refused is not None:
                self.on_refused(clamped)
            return False

        if clamped != self._value:
            self._value = clamped
            self._redraw()
        if notify_change and self.on_change is not None:
            self.on_change(self._value)
        return True

    def set_enabled(self, enabled: bool) -> None:
        self._enabled = enabled
        if not enabled:
            self._dragging = False
        self.configure(cursor="hand2" if enabled else "arrow")
        self._redraw()

    def _x_bounds(self) -> tuple[float, float]:
        w = max(self.winfo_width(), int(self["width"]))
        return float(self.PAD_X), float(w - self.PAD_X)

    def _value_to_x(self, val: int) -> float:
        x0, x1 = self._x_bounds()
        span = self.max_val - self.min_val
        if span <= 0:
            return x0
        ratio = (val - self.min_val) / span
        return x0 + ratio * (x1 - x0)

    def _x_to_value(self, x: float) -> int:
        x0, x1 = self._x_bounds()
        if x1 <= x0:
            return self.min_val
        ratio = max(0.0, min(1.0, (x - x0) / (x1 - x0)))
        return int(round(self.min_val + ratio * (self.max_val - self.min_val)))

    def _on_enter(self, _event: tk.Event) -> None:
        self._hovered = True
        self._redraw()

    def _on_leave(self, _event: tk.Event) -> None:
        self._hovered = False
        self._redraw()

    def _on_press(self, event: tk.Event) -> None:
        if not self._enabled:
            return
        self.focus_set()
        self._dragging = True
        self.set_value(self._x_to_value(event.x), notify_change=True)
        self._redraw()

    def _on_drag(self, event: tk.Event) -> None:
        if not self._enabled or not self._dragging:
            return
        self.set_value(self._x_to_value(event.x), notify_change=True)

    def _on_mouse_release(self, event: tk.Event) -> None:
        if not self._enabled or not self._dragging:
            return
        self._dragging = False
        self.set_value(self._x_to_value(event.x), notify_change=True)
        self._redraw()
        if self.on_release is not None:
            self.on_release(self._value)

    def _nudge(self, delta: int) -> None:
        if not self._enabled:
            return
        if delta < 0 and self._value == self.min_active_val:
            self.set_value(self.min_val, notify_change=True)
        elif delta > 0 and self._value == self.min_val:
            self.set_value(self.min_active_val, notify_change=True)
        else:
            self.set_value(self._value + delta, notify_change=True)

    def _on_key_release(self, _event: tk.Event) -> None:
        if not self._enabled:
            return
        if self.on_release is not None:
            self.on_release(self._value)

    def _redraw(self) -> None:
        self.delete("all")
        x0, x1 = self._x_bounds()

        # 1. Track groove
        track_fill = "#E6E6E6" if self._enabled else "#EDEDED"
        track_outline = "#CCCCCC" if self._enabled else "#DCDCDC"
        self.create_rectangle(
            x0,
            self.TRACK_Y,
            x1,
            self.TRACK_Y + self.TRACK_H,
            fill=track_fill,
            outline=track_outline,
            width=1,
        )

        # 2. Tick marks below track (muted for refused 1..39 range)
        active_tick_color = "#A0A0A0" if self._enabled else "#CCCCCC"
        refused_tick_color = "#DCDCDC" if self._enabled else "#E4E4E4"
        span = self.max_val - self.min_val
        if span > 0 and x1 > x0:
            for i in range(span + 1):
                val = self.min_val + i
                tx = x0 + (i / span) * (x1 - x0)
                self.create_line(
                    tx,
                    self.TICK_TOP,
                    tx,
                    self.TICK_BOTTOM,
                    fill=active_tick_color if self.is_allowed(val) else refused_tick_color,
                    width=1,
                )

        # 3. Pointed pentagon thumb
        cx = self._value_to_x(self._value)
        if not self._enabled:
            thumb_fill = "#CCCCCC"
            thumb_outline = "#B8B8B8"
        elif self._dragging:
            thumb_fill = "#005A9E"
            thumb_outline = "#005A9E"
        elif self._hovered:
            thumb_fill = "#106EBE"
            thumb_outline = "#106EBE"
        else:
            thumb_fill = "#0078D7"
            thumb_outline = "#0078D7"

        points = [
            cx - 5, 3,    # Top-left
            cx + 5, 3,    # Top-right
            cx + 5, 14,   # Bottom-right shoulder
            cx, 18,       # Bottom pointed tip
            cx - 5, 14,   # Bottom-left shoulder
        ]
        self.create_polygon(
            points,
            fill=thumb_fill,
            outline=thumb_outline,
            width=1,
        )


class RefreshButton(tk.Button):
    """Compact square Windows-style manual refresh button (U+21BB)."""

    def __init__(
        self,
        master: tk.Misc,
        command: Callable[[], None],
    ) -> None:
        super().__init__(
            master,
            text="\u21bb",
            font=("Segoe UI", 10),
            width=2,
            height=1,
            bg="#E1E1E1",
            fg="#1A1A1A",
            activebackground="#CCE4F7",
            activeforeground="#000000",
            relief="flat",
            bd=0,
            highlightthickness=1,
            highlightbackground="#ADADAD",
            highlightcolor="#0078D7",
            cursor="hand2",
            command=command,
        )
        self.bind("<Enter>", lambda _e: self.configure(bg="#E5F1FB", highlightbackground="#0078D7"))
        self.bind("<Leave>", lambda _e: self._restore_border())
        self.bind("<FocusIn>", lambda _e: self.configure(highlightthickness=2, highlightbackground="#0078D7"))
        self.bind("<FocusOut>", lambda _e: self._restore_border())

    def _restore_border(self) -> None:
        if self.focus_get() == self:
            self.configure(bg="#E1E1E1", highlightthickness=2, highlightbackground="#0078D7")
        else:
            self.configure(bg="#E1E1E1", highlightthickness=1, highlightbackground="#ADADAD")


# ----------------------------------------------------------------------
# Layer 4: Main Application Window
# ----------------------------------------------------------------------

def create_fan_icon(size: int = 24) -> tk.PhotoImage:
    """Generate a small 3-blade fan icon in memory for the window titlebar."""
    img = tk.PhotoImage(width=size, height=size)
    cx = (size - 1) / 2.0
    cy = (size - 1) / 2.0
    outer_r = size * 0.44
    inner_r = size * 0.14

    for y in range(size):
        row_colors: list[str] = []
        for x in range(size):
            dx = x - cx
            dy = y - cy
            dist = math.hypot(dx, dy)
            color = ""

            if abs(dist - outer_r) <= 0.85 or abs(dist - inner_r) <= 0.85:
                color = "#222222"
            elif inner_r < dist < outer_r:
                angle = math.atan2(dy, dx) + (dist / outer_r) * 0.85
                # Three evenly spaced blades
                sector = (angle % (2.0 * math.pi / 3.0)) / (2.0 * math.pi / 3.0)
                if 0.18 <= sector <= 0.52:
                    color = "#333333"

            if color:
                img.put(color, (x, y))
        _ = row_colors
    return img


class AsusFanControlApp:
    """Main Tkinter controller wiring UI events to AsusFanControl-daemon."""

    BG_COLOR = "#F0F0F0"
    FONT_MAIN = ("Segoe UI", 10)
    FONT_STATUS = ("Segoe UI", 8)

    def __init__(self, root: tk.Tk, client: AsusFanClient) -> None:
        self.root = root
        self.client = client

        self.root.protocol("WM_DELETE_WINDOW", self._on_exit)

        self.root.title("Asus Fan Control")
        self.root.configure(bg=self.BG_COLOR)
        self.root.resizable(False, False)

        try:
            self._icon = create_fan_icon(24)
            self.root.iconphoto(True, self._icon)
        except tk.TclError:
            pass

        self.turn_on_var = tk.BooleanVar(value=False)
        self.value_text_var = tk.StringVar(value="50")
        self.rpm_text_var = tk.StringVar(value="--")
        self.temp_text_var = tk.StringVar(value="--")
        self.status_text_var = tk.StringVar(value="")
        self._closing = False
        self.exit_code = 0

        self._build_ui()
        self._sync_slider_enabled_state(send_command=False)

        # Perform a single initial startup sync & telemetry read (no auto-poll timer)
        self.root.after(50, self._initial_refresh)

    def _build_ui(self) -> None:
        container = tk.Frame(self.root, bg=self.BG_COLOR, padx=18, pady=10)
        container.pack(fill="both", expand=True)

        # Row 0: [✓] Turn on checkbox
        self.check_turn_on = tk.Checkbutton(
            container,
            text="Turn on",
            variable=self.turn_on_var,
            command=self._on_toggle_turn_on,
            font=self.FONT_MAIN,
            bg=self.BG_COLOR,
            fg="#111111",
            activebackground=self.BG_COLOR,
            activeforeground="#111111",
            selectcolor="#FFFFFF",
            bd=0,
            highlightthickness=0,
            cursor="hand2",
        )
        self.check_turn_on.grid(row=0, column=0, columnspan=3, sticky="w", pady=(0, 6))

        # Row 1: Custom Windows trackbar slider (0 or 40..100; 1..39 refused)
        self.slider = WindowsTrackbar(
            container,
            min_val=0,
            max_val=100,
            min_active_val=40,
            initial_val=50,
            width=350,
            height=28,
            bg=self.BG_COLOR,
            on_change=self._on_slider_drag,
            on_release=self._on_slider_release,
            on_refused=self._on_slider_refused,
        )
        self.slider.grid(row=1, column=0, columnspan=3, sticky="ew", pady=(0, 8))

        # Row 2: Current value: <0 or 40..100>
        val_row = tk.Frame(container, bg=self.BG_COLOR)
        val_row.grid(row=2, column=0, columnspan=3, sticky="w", pady=(0, 8))

        tk.Label(
            val_row,
            text="Current value:",
            font=self.FONT_MAIN,
            bg=self.BG_COLOR,
            fg="#111111",
        ).pack(side="left")

        tk.Label(
            val_row,
            textvariable=self.value_text_var,
            font=self.FONT_MAIN,
            bg=self.BG_COLOR,
            fg="#111111",
        ).pack(side="left", padx=(14, 0))

        # Row 3: [↻] Current RPM: <rpm>
        self.btn_refresh_rpm = RefreshButton(container, command=self.refresh_rpm)
        self.btn_refresh_rpm.grid(row=3, column=0, sticky="w", pady=(0, 6))

        tk.Label(
            container,
            text="Current RPM:",
            font=self.FONT_MAIN,
            bg=self.BG_COLOR,
            fg="#111111",
        ).grid(row=3, column=1, sticky="w", padx=(12, 0), pady=(0, 6))

        tk.Label(
            container,
            textvariable=self.rpm_text_var,
            font=self.FONT_MAIN,
            bg=self.BG_COLOR,
            fg="#111111",
        ).grid(row=3, column=2, sticky="w", padx=(14, 0), pady=(0, 6))

        # Row 4: [↻] Current CPU temp: <temp>
        self.btn_refresh_temp = RefreshButton(container, command=self.refresh_cpu_temp)
        self.btn_refresh_temp.grid(row=4, column=0, sticky="w")

        tk.Label(
            container,
            text="Current CPU temp:",
            font=self.FONT_MAIN,
            bg=self.BG_COLOR,
            fg="#111111",
        ).grid(row=4, column=1, sticky="w", padx=(12, 0))

        tk.Label(
            container,
            textvariable=self.temp_text_var,
            font=self.FONT_MAIN,
            bg=self.BG_COLOR,
            fg="#111111",
        ).grid(row=4, column=2, sticky="w", padx=(14, 0))

        # Row 5: Collapsed until an error or refused-input notice is active
        self.lbl_status = tk.Label(
            container,
            textvariable=self.status_text_var,
            font=self.FONT_STATUS,
            bg=self.BG_COLOR,
            fg="#A4262C",
            anchor="w",
        )
        self.lbl_status.grid(row=5, column=0, columnspan=3, sticky="ew", pady=(6, 0))
        self.lbl_status.grid_remove()

        container.grid_columnconfigure(2, weight=1)

    def _show_notice(self, message: str) -> None:
        if self._closing:
            return
        self.status_text_var.set(message)
        self.lbl_status.grid()

    @staticmethod
    def _is_pipe_missing_error(exc: Exception) -> bool:
        if isinstance(exc, (FileNotFoundError, BrokenPipeError, ConnectionError)):
            return True
        if isinstance(exc, OSError):
            # WinError 2 (ERROR_FILE_NOT_FOUND), 109 (ERROR_BROKEN_PIPE),
            # 232 (ERROR_NO_DATA / pipe is being closed)
            winerr = getattr(exc, "winerror", None)
            if winerr in (2, 109, 232) or exc.errno == errno.ENOENT:
                return True
        return False

    def _handle_exception(self, exc: Exception) -> None:
        if self._closing:
            return
        if self._is_pipe_missing_error(exc):
            self._closing = True
            self.exit_code = 1
            messagebox.showerror(
                "Asus Fan Control",
                f"Named pipe not found or disconnected:\n{self.client.pipe_path}\n\n"
                "Please ensure AsusFanControl-daemon is running. The application will now close.",
                parent=self.root,
            )
            self.root.destroy()
            return
        self._show_notice(str(exc))

    def _clear_error(self) -> None:
        if self._closing:
            return
        if self.status_text_var.get():
            self.status_text_var.set("")
            self.lbl_status.grid_remove()

    def _sync_slider_enabled_state(self, send_command: bool) -> None:
        if self._closing:
            return
        is_on = self.turn_on_var.get()
        self.slider.set_enabled(is_on)

        if not send_command:
            return

        try:
            if is_on:
                # Apply the current slider percentage when enabling manual mode
                self.client.set_fan_speeds(self.slider.value)
            else:
                # Checked -> unchecked transition resets all fans to automatic (0%)
                self.client.set_fan_speeds(0)
            self._clear_error()
        except (OSError, ProtocolError, RuntimeError, ValueError) as exc:
            self._handle_exception(exc)

    def _on_toggle_turn_on(self) -> None:
        if self._closing:
            return
        self._sync_slider_enabled_state(send_command=True)

    def _on_slider_drag(self, new_val: int) -> None:
        if self._closing:
            return
        # Update numeric label live while dragging; do not send IPC frame yet
        self.value_text_var.set(str(new_val))
        self._clear_error()

    def _on_slider_refused(self, refused_val: int) -> None:
        self._show_notice(f"Value {refused_val}% refused (allowed: 0% or 40-100%)")

    def _on_slider_release(self, final_val: int) -> None:
        if self._closing:
            return
        # Send set_fan_speeds only on mouse/key release
        self.value_text_var.set(str(final_val))
        if not self.turn_on_var.get():
            return

        try:
            self.client.set_fan_speeds(final_val)
            self._clear_error()
        except (OSError, ProtocolError, RuntimeError, ValueError) as exc:
            self._handle_exception(exc)

    def refresh_rpm(self) -> None:
        """Manually query fan RPMs via get_fan_speeds."""
        if self._closing:
            return
        try:
            rpms = self.client.get_fan_speeds()
            self.rpm_text_var.set(", ".join(str(r) for r in rpms) if rpms else "0")
            self._clear_error()
        except (OSError, ProtocolError, RuntimeError) as exc:
            self._handle_exception(exc)

    def refresh_cpu_temp(self) -> None:
        """Manually query CPU temperature via get_cpu_temp."""
        if self._closing:
            return
        try:
            temp = self.client.get_cpu_temp()
            self.temp_text_var.set(str(temp))
            self._clear_error()
        except (OSError, ProtocolError, RuntimeError) as exc:
            self._handle_exception(exc)

    def _initial_refresh(self) -> None:
        # Sync initial unchecked UI state (0% / auto) to the daemon on startup
        self._sync_slider_enabled_state(send_command=True)
        if not self._closing:
            self.refresh_rpm()
        if not self._closing:
            self.refresh_cpu_temp()

    def _on_exit(self) -> None:
            try:
                # Run pre-destruction commands here while widgets and client are active
                self.client.set_fan_speeds(0)
                self.client.close()
            finally:
                self.root.destroy()


def main() -> int:
    pipe_path = sys.argv[1] if len(sys.argv) > 1 else DEFAULT_PIPE_PATH
    root = tk.Tk()
    client = AsusFanClient(pipe_path=pipe_path)
    app = AsusFanControlApp(root, client)
    root.mainloop()
    return app.exit_code


if __name__ == "__main__":
    raise SystemExit(main())
