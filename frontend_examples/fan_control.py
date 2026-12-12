#!/usr/bin/env python3
r"""
AsusFanControl-daemon Named Pipe Quick Reference Client (Python 3)

This script demonstrates how any language can communicate with
AsusFanControl-daemon over its local Windows named pipe using standard
file I/O and UTF-8 JSON.

1. TRANSPORT & FRAMING SPECIFICATION
- Pipe Path : \\.\pipe\AsusFanControl
- Transport : Full-duplex byte stream (Windows named pipe), UTF-8 (no BOM)
- Framing   : One compact JSON object per line terminated by '\n' (0x0A).
              Flush immediately after writing each request.
              Receivers accept '\n' or '\r\n' and cap frames at 65536 bytes.

2. EXAMPLE IMPLEMENTATION
Command 1: get_fan_speed (CLI: `get [--fan INDEX]`)
  Queries the rotational speed (RPM) of a single zero-based fan index.
  - Request : {"type":"get_fan_speed","fan_index":0}\n
                  - fan_index: uint8 (0..=255)
  - Response: {"type":"fan_speed","fan_index":0,"rpm":2400}\n
                  - fan_index: uint8
                  - rpm      : int32 (revolutions per minute)
  - Error   : {"type":"error","code":"invalid_fan_index","message":"..."}\n

Command 2: set_fan_speeds (CLI: `set PERCENT`)
  Sets the target speed percentage across all managed fans.
  - Request : {"type":"set_fan_speeds","percent":50}\n
                  - percent: uint8 (0..=100)
  - Response: {"type":"ok"}\n
  - Error   : {"type":"error","code":"invalid_argument","message":"..."}\n

General Error Codes:
  invalid_argument | invalid_fan_index | driver_error | internal_error

Notes:
  See /crates/asus-fan-protocol/src/lib.rs for other available commands
"""

import argparse
import json
import os
import re
import sys
from typing import Any

# ----------------------------------------------------------------------
# Constants & Exceptions
# ----------------------------------------------------------------------

DEFAULT_PIPE_PATH = r"\\.\pipe\AsusFanControl"
MAX_FRAME_SIZE = 65536
UINT_PATTERN = re.compile(r"(?:0|[1-9][0-9]*)")


class ProtocolError(Exception):
    """Raised when transport framing or response schema validation fails."""


# ----------------------------------------------------------------------
# Layer 1: Wire Framing & Pipe Transport
# ----------------------------------------------------------------------

def encode_frame(payload: dict[str, Any]) -> bytes:
    """Serialize a request dictionary into a compact UTF-8 NDJSON frame."""
    body = json.dumps(payload, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    frame = body + b"\n"
    if len(frame) > MAX_FRAME_SIZE:
        raise ProtocolError(
            f"MessageTooLarge: encoded request is {len(frame)} bytes (max {MAX_FRAME_SIZE})"
        )
    return frame


def read_frame(stream: Any) -> dict[str, Any]:
    """Read and parse one newline-delimited JSON response frame."""
    raw_line = stream.readline(MAX_FRAME_SIZE + 1)
    if len(raw_line) == 0:
        raise ProtocolError("UnexpectedEof: pipe closed at frame boundary before response")
    if len(raw_line) > MAX_FRAME_SIZE or (
        len(raw_line) == MAX_FRAME_SIZE and not raw_line.endswith(b"\n")
    ):
        raise ProtocolError(
            f"MessageTooLarge: response frame exceeded {MAX_FRAME_SIZE} bytes"
        )
    if not raw_line.endswith(b"\n"):
        raise ProtocolError("UnexpectedEof: stream closed before trailing newline")

    # Strip '\n' and optional preceding '\r'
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
        raise ProtocolError("Json: response must be a JSON object with a string 'type' field")
    return parsed


def send_request(pipe_path: str, payload: dict[str, Any]) -> dict[str, Any]:
    """Open the named pipe, write one request frame, flush, and read one response."""
    if os.name != "nt":
        raise OSError(
            f"Windows named pipes are only supported on Windows (detected os.name={os.name!r})"
        )

    frame = encode_frame(payload)
    with open(pipe_path, "r+b", buffering=0) as pipe:
        view = memoryview(frame)
        written = 0
        while written < len(view):
            written += pipe.write(view[written:])
        pipe.flush()
        return read_frame(pipe)


# ----------------------------------------------------------------------
# Layer 2: Protocol Commands & Response Validation
# ----------------------------------------------------------------------

def expect_response(response: dict[str, Any], expected_type: str) -> dict[str, Any]:
    """Handle service error frames and confirm the expected response variant."""
    msg_type = response["type"]
    if msg_type == "error":
        code = response.get("code")
        message = response.get("message")
        if not isinstance(code, str) or not isinstance(message, str):
            raise ProtocolError("Json: malformed error response fields")
        raise RuntimeError(f"Service error [{code}]: {message}")

    if msg_type != expected_type:
        raise ProtocolError(
            f"Json: unexpected response type {msg_type!r} (expected {expected_type!r})"
        )
    return response


def get_fan_speed(pipe_path: str, fan_index: int) -> dict[str, Any]:
    """Execute `get_fan_speed` and validate the `fan_speed` response."""
    if type(fan_index) is not int or not (0 <= fan_index <= 255):
        raise ValueError(f"fan_index must be in range 0..=255 (got {fan_index!r})")

    request = {"type": "get_fan_speed", "fan_index": fan_index}
    response = expect_response(send_request(pipe_path, request), "fan_speed")

    resp_index = response.get("fan_index")
    rpm = response.get("rpm")
    if type(resp_index) is not int or not (0 <= resp_index <= 255):
        raise ProtocolError("Json: invalid 'fan_index' in fan_speed response")
    if type(rpm) is not int:
        raise ProtocolError("Json: invalid 'rpm' in fan_speed response")
    return response


def set_fan_speeds(pipe_path: str, percent: int) -> dict[str, Any]:
    """Execute `set_fan_speeds` (all fans) and validate the `ok` response."""
    if type(percent) is not int or not (0 <= percent <= 100):
        raise ValueError(f"percent must be in range 0..=100 (got {percent!r})")

    if (1 <= percent <= 39):
        raise ValueError(f"percent must be in range 40..=100 (got {percent!r})")

    request = {"type": "set_fan_speeds", "percent": percent}
    return expect_response(send_request(pipe_path, request), "ok")


# ----------------------------------------------------------------------
# Layer 3: CLI Argument Parsing & Entrypoint
# ----------------------------------------------------------------------

def parse_uint_in_range(raw: str, max_value: int, label: str) -> int:
    """Validate a decimal integer in 0..=max_value without leading zeros."""
    if UINT_PATTERN.fullmatch(raw) is None:
        raise argparse.ArgumentTypeError(
            f"invalid {label} {raw!r}: expected an integer from 0 to {max_value} without leading zeros"
        )
    value = int(raw, 10)
    if value > max_value:
        raise argparse.ArgumentTypeError(
            f"invalid {label} {value}: must be in range 0..={max_value}"
        )
    return value


def parse_fan_index(raw: str) -> int:
    return parse_uint_in_range(raw, 255, "fan index")


def parse_percent(raw: str) -> int:
    return parse_uint_in_range(raw, 100, "fan speed percent")


def build_parser() -> argparse.ArgumentParser:
    common_options = argparse.ArgumentParser(add_help=False)
    common_options.add_argument(
        "--pipe",
        default=DEFAULT_PIPE_PATH,
        help=f"Windows named pipe path (default: {DEFAULT_PIPE_PATH}).",
    )
    common_options.add_argument(
        "--json",
        action="store_true",
        dest="json_output",
        help="Print the raw validated JSON response object.",
    )

    parser = argparse.ArgumentParser(
        description="Reference CLI client for AsusFanControl-daemon."
    )
    subparsers = parser.add_subparsers(dest="command", required=True)

    get_parser = subparsers.add_parser(
        "get",
        parents=[common_options],
        help="Query current RPM of a single fan (get_fan_speed).",
    )
    get_parser.add_argument(
        "-f",
        "--fan",
        type=parse_fan_index,
        default=0,
        help="Zero-based fan index (0..255, default: 0).",
    )

    set_parser = subparsers.add_parser(
        "set",
        parents=[common_options],
        help="Set target speed percentage for all fans (set_fan_speeds).",
    )
    set_parser.add_argument(
        "percent",
        type=parse_percent,
        help="Target fan speed percentage (0..100).",
    )

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    try:
        if args.command == "get":
            response = get_fan_speed(args.pipe, args.fan)
            if args.json_output:
                print(json.dumps(response, separators=(",", ":")))
            else:
                print(f"Fan {response['fan_index']}: {response['rpm']} RPM")
        elif args.command == "set":
            response = set_fan_speeds(args.pipe, args.percent)
            if args.json_output:
                print(json.dumps(response, separators=(",", ":")))
            else:
                print(f"All fans set to {args.percent}% (ok)")
    except (OSError, ProtocolError, RuntimeError, ValueError) as exc:
        print(f"Error: {exc}", file=sys.stderr)
        return 1

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
