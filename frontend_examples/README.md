# AsusFanControl-daemon Named Pipe Reference Client

## Purpose

This folder contains a minimal reference implementation for talking to AsusFanControl-daemon over its local Windows named pipe (\\.\pipe\AsusFanControl) via newline-delimited JSON (NDJSON), alongside a Python and Tkinter client replicating the original AsusFanControl (by [@Karmel0x](https://github.com/Karmel0x/AsusFanControl/)) with only the standard library.

It illustrates the core transport and framing mechanics required by the wire specification:

* Opening a full-duplex connection to the Windows named pipe.
* Serializing UTF-8 JSON requests terminated by a single Line Feed (`\n`, `0x0A`) and flushing immediately.
* Reading and validating line-delimited JSON responses (`fan_speed`, `ok`, and `error`).

## Support & Maintenance Notice

* Best-Effort Reference Only: This script is provided strictly as an educational and integration reference on a best-effort basis.
* Not Maintained: This implementation will **not** be actively updated, maintained, or extended as the daemon evolves.
* Implement Your Own Client: Do not depend on this script for production workloads. Use it to understand the wire format, then build and maintain your own client tailored to your target programming language, error-handling needs, and application lifecycle.
