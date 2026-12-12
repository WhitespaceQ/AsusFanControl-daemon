# Pre-initialize resource variables to $null so the finally block remains safe
# under Set-StrictMode -Version Latest if an exception occurs before assignment.
$pipe = $null
$writer = $null
$reader = $null

try {
    # Instantiate a bidirectional client stream targeting the local machine ('.')
    # and the pipe name 'AsusFanControl' (resolves to \\.\pipe\AsusFanControl).
    $pipe = [System.IO.Pipes.NamedPipeClientStream]::new(
        '.',
        'AsusFanControl',
        [System.IO.Pipes.PipeDirection]::InOut
    )

    # Attempt to connect to the daemon within a 2000 ms (2 s) timeout; throws
    # TimeoutException or IOException if the service is stopped or busy.
    $pipe.Connect(2000)

    # Configure UTF-8 without a byte-order mark ($false); a leading BOM (EF BB BF)
    # would corrupt the opening '{' of the JSON frame on the server.
    $utf8NoBom = [System.Text.UTF8Encoding]::new($false)

    # Wrap the pipe in buffered text adapters with a 1024-byte buffer and
    # leaveOpen = $true so disposing $writer does not close $pipe prematurely.
    $writer = [System.IO.StreamWriter]::new($pipe, $utf8NoBom, 1024, $true)
    $reader = [System.IO.StreamReader]::new($pipe, $utf8NoBom, $false, 1024, $true)

    # Serialize a compact get_fan_speed request for fan 0 terminated by a single
    # LF ('\n', 0x0A) rather than WriteLine(), which emits CRLF ('\r\n') on Windows.
    $writer.Write('{"type":"get_fan_speed","fan_index":0}' + "`n")

    # Flush the StreamWriter buffer immediately so the daemon receives the complete
    # frame instead of waiting on an unflushed client buffer.
    $writer.Flush()

    # Block until the daemon emits one newline-delimited JSON response line and
    # emit that raw string to standard output.
    $reader.ReadLine()
}
finally {
    # Release wrappers and the underlying Win32 pipe handle in reverse creation
    # order even if connection, write, or read throws an exception.
    if ($null -ne $reader) { $reader.Dispose() }
    if ($null -ne $writer) { $writer.Dispose() }
    if ($null -ne $pipe) { $pipe.Dispose() }
}
