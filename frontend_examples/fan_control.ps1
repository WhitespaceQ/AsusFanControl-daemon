<#
AsusFanControl-daemon Named Pipe Reference Client (PowerShell)

This script demonstrates how any language can communicate with
AsusFanControl-daemon over its local Windows named pipe using standard
stream I/O and UTF-8 JSON.

1. Transport & Framing Specification
- Pipe Path : \\.\pipe\AsusFanControl
- Transport : Full-duplex byte stream (Windows named pipe), UTF-8 (no BOM)
- Framing   : One compact JSON object per line terminated by '\n' (0x0A).
              Flush immediately after writing each request.
              Receivers accept '\n' or '\r\n' and cap frames at 65536 bytes.

2. Implemented Commands
Command 1: get_fan_speed (CLI: .\fan-control.ps1 get [-Fan INDEX])
  Queries the rotational speed (RPM) of a single zero-based fan index.
  - Request : {"type":"get_fan_speed","fan_index":0}\n
                  - fan_index: uint8 (0..=255)
  - Response: {"type":"fan_speed","fan_index":0,"rpm":2400}\n
                  - fan_index: uint8
                  - rpm      : int32 (revolutions per minute)
  - Error   : {"type":"error","code":"invalid_fan_index","message":"..."}\n

Command 2: set_fan_speeds (CLI: .\fan-control.ps1 set PERCENT)
  Sets the target speed percentage across all managed fans.
  - Request : {"type":"set_fan_speeds","percent":50}\n
                  - percent: uint8 (0..=100)
  - Response: {"type":"ok"}\n
  - Error   : {"type":"error","code":"invalid_argument","message":"..."}\n

General Error Codes:
   invalid_argument | invalid_fan_index | driver_error | internal_error

Notes:
   See /crates/asus-fan-protocol/src/lib.rs for other available commands
#>

param(
    [Parameter(Position = 0)]
    [AllowEmptyString()]
    [string]$Command,

    [Parameter(Position = 1)]
    [AllowEmptyString()]
    [string]$Percent,

    [AllowEmptyString()]
    [string]$Fan = '0',

    [string]$Pipe = '\\.\pipe\AsusFanControl',

    [switch]$Json,

    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$ExtraArgs
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# ----------------------------------------------------------------------
# Constants
# ----------------------------------------------------------------------

$script:MaxFrameSize = 65536
$script:ConnectTimeoutMs = 2000
$script:Utf8NoBom = [System.Text.UTF8Encoding]::new($false, $true)
$script:StrictUintRegex = [regex]::new('\A(?:0|[1-9][0-9]*)\z')
$script:PipePathRegex = [regex]::new('\A\\\\([^\\]+)\\pipe\\(.+)\z')

# ----------------------------------------------------------------------
# Layer 1: Wire Framing & Pipe Transport
# ----------------------------------------------------------------------

function Resolve-PipeTarget {
    param([Parameter(Mandatory = $true)][string]$PipePath)

    $match = $script:PipePathRegex.Match($PipePath)
    if (-not $match.Success) {
        throw "Invalid named pipe path '$PipePath': expected format '\\<server>\pipe\<name>'."
    }

    return [pscustomobject]@{
        ServerName = $match.Groups[1].Value
        PipeName   = $match.Groups[2].Value
    }
}

function ConvertTo-WireFrame {
    param([Parameter(Mandatory = $true)][System.Collections.IDictionary]$Payload)

    $jsonLine = $Payload | ConvertTo-Json -Compress -Depth 4
    $frameBytes = $script:Utf8NoBom.GetBytes($jsonLine + "`n")
    if ($frameBytes.Length -gt $script:MaxFrameSize) {
        throw "MessageTooLarge: encoded request is $($frameBytes.Length) bytes (max $($script:MaxFrameSize))."
    }
    return $frameBytes
}

function Read-WireFrame {
    param([Parameter(Mandatory = $true)][System.IO.Stream]$Stream)

    $buffer = [System.Collections.Generic.List[byte]]::new()
    $foundNewline = $false

    while ($buffer.Count -le $script:MaxFrameSize) {
        $nextByte = $Stream.ReadByte()
        if ($nextByte -eq -1) {
            if ($buffer.Count -eq 0) {
                throw 'UnexpectedEof: pipe closed at frame boundary before response.'
            }
            throw 'UnexpectedEof: stream closed before trailing newline.'
        }

        if ($nextByte -eq 0x0A) {
            $foundNewline = $true
            break
        }

        $buffer.Add([byte]$nextByte)
    }

    # Total wire frame includes the terminating '\n' byte
    if (-not $foundNewline -or ($buffer.Count + 1) -gt $script:MaxFrameSize) {
        throw "MessageTooLarge: response frame exceeded $($script:MaxFrameSize) bytes."
    }

    # Strip optional immediately preceding '\r' (0x0D)
    if ($buffer.Count -gt 0 -and $buffer[$buffer.Count - 1] -eq 0x0D) {
        $buffer.RemoveAt($buffer.Count - 1)
    }

    if ($buffer.Count -eq 0) {
        throw 'Json: received empty line.'
    }

    try {
        $text = $script:Utf8NoBom.GetString($buffer.ToArray())
    }
    catch {
        throw "Json: invalid UTF-8 in response ($($_.Exception.Message))."
    }

    try {
        $parsed = $text | ConvertFrom-Json
    }
    catch {
        throw "Json: malformed JSON ($($_.Exception.Message))."
    }

    if ($parsed -isnot [System.Management.Automation.PSCustomObject]) {
        throw 'Json: response must be a JSON object.'
    }

    $typeProp = $parsed.PSObject.Properties['type']
    if ($null -eq $typeProp -or $typeProp.Value -isnot [string]) {
        throw "Json: response object must contain a string 'type' field."
    }

    return $parsed
}

function Send-PipeRequest {
    param(
        [Parameter(Mandatory = $true)][string]$PipePath,
        [Parameter(Mandatory = $true)][System.Collections.IDictionary]$Payload
    )

    if ($PSVersionTable.PSEdition -eq 'Core' -and -not $IsWindows) {
        throw 'Windows named pipes are only supported on Windows.'
    }

    $target = Resolve-PipeTarget -PipePath $PipePath
    $frameBytes = ConvertTo-WireFrame -Payload $Payload

    $client = $null
    try {
        $client = [System.IO.Pipes.NamedPipeClientStream]::new(
            $target.ServerName,
            $target.PipeName,
            [System.IO.Pipes.PipeDirection]::InOut
        )
        $client.Connect($script:ConnectTimeoutMs)

        $client.Write($frameBytes, 0, $frameBytes.Length)
        $client.Flush()

        return Read-WireFrame -Stream $client
    }
    finally {
        if ($null -ne $client) {
            $client.Dispose()
        }
    }
}

# ----------------------------------------------------------------------
# Layer 2: Protocol Commands & Response Validation
# ----------------------------------------------------------------------

function Assert-ExpectedResponse {
    param(
        [Parameter(Mandatory = $true)][psobject]$Response,
        [Parameter(Mandatory = $true)][string]$ExpectedType
    )

    if ($Response.type -eq 'error') {
        $codeProp = $Response.PSObject.Properties['code']
        $msgProp = $Response.PSObject.Properties['message']
        if ($null -eq $codeProp -or $codeProp.Value -isnot [string] -or
            $null -eq $msgProp -or $msgProp.Value -isnot [string]) {
            throw 'Json: malformed error response fields.'
        }
        throw "Service error [$($codeProp.Value)]: $($msgProp.Value)"
    }

    if ($Response.type -ne $ExpectedType) {
        throw "Json: unexpected response type '$($Response.type)' (expected '$ExpectedType')."
    }

    return $Response
}

function Invoke-GetFanSpeed {
    param(
        [Parameter(Mandatory = $true)][string]$PipePath,
        [Parameter(Mandatory = $true)][int]$FanIndex
    )

    if ($FanIndex -lt 0 -or $FanIndex -gt 255) {
        throw "fan_index must be in range 0..=255 (got $FanIndex)."
    }

    $request = [ordered]@{
        type      = 'get_fan_speed'
        fan_index = $FanIndex
    }
    $response = Assert-ExpectedResponse -Response (Send-PipeRequest -PipePath $PipePath -Payload $request) -ExpectedType 'fan_speed'

    $idxProp = $response.PSObject.Properties['fan_index']
    $rpmProp = $response.PSObject.Properties['rpm']
    if ($null -eq $idxProp -or ($idxProp.Value -isnot [int] -and $idxProp.Value -isnot [long]) -or
        $idxProp.Value -lt 0 -or $idxProp.Value -gt 255) {
        throw "Json: invalid 'fan_index' in fan_speed response."
    }
    if ($null -eq $rpmProp -or ($rpmProp.Value -isnot [int] -and $rpmProp.Value -isnot [long])) {
        throw "Json: invalid 'rpm' in fan_speed response."
    }

    return $response
}

function Invoke-SetFanSpeeds {
    param(
        [Parameter(Mandatory = $true)][string]$PipePath,
        [Parameter(Mandatory = $true)][int]$TargetPercent
    )

    if ($TargetPercent -lt 0 -or $TargetPercent -gt 100) {
        throw "percent must be in range 0..=100 (got $TargetPercent)."
    }

    $request = [ordered]@{
        type    = 'set_fan_speeds'
        percent = $TargetPercent
    }
    return Assert-ExpectedResponse -Response (Send-PipeRequest -PipePath $PipePath -Payload $request) -ExpectedType 'ok'
}

# ----------------------------------------------------------------------
# Layer 3: CLI Argument Validation & Entrypoint
# ----------------------------------------------------------------------

function ConvertTo-ValidatedUInt {
    param(
        [AllowEmptyString()][string]$Raw,
        [Parameter(Mandatory = $true)][int]$MaxValue,
        [Parameter(Mandatory = $true)][string]$Label
    )

    if ([string]::IsNullOrEmpty($Raw) -or -not $script:StrictUintRegex.IsMatch($Raw)) {
        throw "Invalid $Label '$Raw': expected an integer from 0 to $MaxValue without leading zeros."
    }

    [int]$parsed = 0
    if (-not [int]::TryParse($Raw, [System.Globalization.NumberStyles]::None, [System.Globalization.CultureInfo]::InvariantCulture, [ref]$parsed) -or
        $parsed -gt $MaxValue) {
        throw "Invalid $Label '$Raw': must be in range 0..=$MaxValue."
    }

    return $parsed
}

try {
    if ($null -ne $ExtraArgs -and $ExtraArgs.Count -gt 0) {
        throw "Unexpected positional arguments: $($ExtraArgs -join ' ')."
    }

    if ([string]::IsNullOrEmpty($Command)) {
        throw 'Missing command. Usage: .\fan-control.ps1 <get|set> [options]'
    }

    switch -Exact ($Command) {
        'get' {
            if ($PSBoundParameters.ContainsKey('Percent')) {
                throw "Unexpected positional argument '$Percent' for 'get' command. Use -Fan <0..255>."
            }

            $fanIndex = ConvertTo-ValidatedUInt -Raw $Fan -MaxValue 255 -Label 'fan index'
            $response = Invoke-GetFanSpeed -PipePath $Pipe -FanIndex $fanIndex

            if ($Json) {
                $response | ConvertTo-Json -Compress
            }
            else {
                "Fan $($response.fan_index): $($response.rpm) RPM"
            }
        }
        'set' {
            if ($PSBoundParameters.ContainsKey('Fan')) {
                throw "Parameter -Fan is not valid for 'set' (which sets all fans)."
            }
            if (-not $PSBoundParameters.ContainsKey('Percent')) {
                throw "Missing required percent argument (0..100) for 'set' command."
            }

            $targetPercent = ConvertTo-ValidatedUInt -Raw $Percent -MaxValue 100 -Label 'fan speed percent'
            $response = Invoke-SetFanSpeeds -PipePath $Pipe -TargetPercent $targetPercent

            if ($Json) {
                $response | ConvertTo-Json -Compress
            }
            else {
                "All fans set to $targetPercent% (ok)"
            }
        }
        default {
            throw "Unknown command '$Command': expected 'get' or 'set'."
        }
    }

    exit 0
}
catch {
    [Console]::Error.WriteLine("Error: $($_.Exception.Message)")
    exit 1
}
