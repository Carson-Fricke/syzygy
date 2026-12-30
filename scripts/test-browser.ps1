param([string]$Base, [string]$PreviewUrl)
$ErrorActionPreference = 'Stop'
if (!$Base) {
    $exe = & "$PSScriptRoot\browser.ps1" -Build
    $Base = Split-Path -Parent $exe
}
Add-Type -AssemblyName System.Windows.Forms
$parent = New-Object System.Windows.Forms.Form
$parent.ShowInTaskbar = $false
$parent.StartPosition = 'Manual'
$parent.Left = -32000
$parent.Width = 1000
$parent.Height = 720
$parent.Show()
$listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
if ($PreviewUrl) {
    if ($PreviewUrl -notmatch '^http://127\.0\.0\.1:\d+/') { throw 'Expected a loopback preview' }
    $url = $PreviewUrl
} else {
    $listener.Start()
    $url = "http://127.0.0.1:$($listener.LocalEndpoint.Port)/"
}
$p=[System.Diagnostics.Process]::new()
$p.StartInfo.FileName="$base\syzygy-browser.exe"
$p.StartInfo.WorkingDirectory=$base
$p.StartInfo.CreateNoWindow=$true
$p.StartInfo.WindowStyle='Hidden'
$p.StartInfo.UseShellExecute=$false
$p.StartInfo.RedirectStandardInput=$true
$p.StartInfo.RedirectStandardOutput=$true
$p.StartInfo.RedirectStandardError=$true
[void]$p.Start()
$err=$p.StandardError.ReadToEndAsync()
function Send-BrowserCommand($argsMap) {
    $p.StandardInput.WriteLine(($argsMap | ConvertTo-Json -Compress -Depth 6))
}
function Wait-BrowserEvent([string]$Name) {
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        $line = $p.StandardOutput.ReadLineAsync()
        while (!$line.IsCompleted) {
            [Windows.Forms.Application]::DoEvents()
            if (!$PreviewUrl -and $listener.Pending()) {
                $client = $listener.AcceptTcpClient()
                $stream = $client.GetStream()
                $reader = [IO.StreamReader]::new($stream)
                $stream.ReadTimeout = 1000
                try { while ($reader.ReadLine()) {} } catch { $client.Close(); continue }
                $bytes = [Text.Encoding]::ASCII.GetBytes("HTTP/1.1 200 OK" + [Environment]::NewLine + "Content-Type: text/html" + [Environment]::NewLine + "Connection: close" + [Environment]::NewLine * 2 + "<title>Smoke test</title><body style='background:lime;height:4000px'><button onclick='this.innerText=42'>Test</button><script>console.log('hello')</script></body>")
                $stream.Write($bytes,0,$bytes.Length)
                $client.Close()
            }
            if ($timer.Elapsed.TotalSeconds -gt 20) { throw "Timeout waiting for $Name" }
            Start-Sleep -Milliseconds 5
        }
        if (!$line.Result) { throw "Host exited $($p.ExitCode)" }
        $e = $line.Result | ConvertFrom-Json
        Write-Host ($line.Result.Substring(0,[math]::Min(95,$line.Result.Length)))
        if ($e.event -eq 'error') { throw $e.data }
        $script:seen[$e.event] = $e
    } while ($e.event -ne $Name)
    return $e.data
}
$seen = @{}
try {
    Wait-BrowserEvent ready | Out-Null
    Send-BrowserCommand @{op='open'; id=1; host=$parent.Handle.ToString(); url=$url}
    Send-BrowserCommand @{op='bounds'; id=1; x=0; y=0; w=800; h=600; scale=1.0; visible=$true}
    Wait-BrowserEvent loaded | Out-Null
    if (!$seen.paint) { Wait-BrowserEvent paint | Out-Null }
    Send-BrowserCommand @{op='cdp';id=1;request=1;method='Runtime.evaluate';params=@{expression="document.querySelector('button').click();document.body.innerText";returnByValue=$true}}
    if ((Wait-BrowserEvent result | ConvertFrom-Json).result.value.Trim() -ne '42') { throw 'Click failed' }
    Send-BrowserCommand @{op='console';id=1;request=2}
    if ((Wait-BrowserEvent result) -notmatch 'hello') { throw 'Console unavailable' }
    Send-BrowserCommand @{op='network';id=1;request=3}
    if ((Wait-BrowserEvent result) -notmatch '200 http') { throw 'Network unavailable' }
    Send-BrowserCommand @{op='cdp';id=1;request=4;method='Page.captureScreenshot';params=@{format='png'}}
    $png = (Wait-BrowserEvent result | ConvertFrom-Json).data
    if (!$png.StartsWith('iVBOR') -or $png.Length -lt 500) { throw 'PNG capture failed' }
    # Two live panes. Exercise resizing, unmount/remount and independent scroll state.
    Send-BrowserCommand @{op='open';id=2;host=$parent.Handle.ToString();url=$url}
    Send-BrowserCommand @{op='bounds';id=2;x=490;y=0;w=460;h=600;scale=1.0;visible=$true}
    Wait-BrowserEvent loaded | Out-Null
    if ($seen.paint.id -ne 2) { Wait-BrowserEvent paint | Out-Null }
    Send-BrowserCommand @{op='cdp';id=1;request=9;method='Runtime.evaluate';params=@{expression="window.ticks=[];requestAnimationFrame(function sample(t){ticks.push(t);if(ticks.length<300)requestAnimationFrame(sample)})";returnByValue=$true}}
    Wait-BrowserEvent result | Out-Null
    $watch = [Diagnostics.Stopwatch]::StartNew()
    for ($i=0; $i -lt 60; $i++) {
        Send-BrowserCommand @{op='bounds';id=1;x=0;y=0;w=(350+2*$i);h=600;scale=1.0;visible=$true}
        [Windows.Forms.Application]::DoEvents()
        Start-Sleep -Milliseconds 10
    }
    Send-BrowserCommand @{op='bounds';id=2;visible=$false}
    Send-BrowserCommand @{op='bounds';id=2;x=490;y=0;w=460;h=600;scale=1.0;visible=$true}
    foreach ($tab in 1,2) {
        $width = if ($tab -eq 1) { 468 } else { 460 }
        # WasResized schedules a renderer resize. A command response can beat that frame.
        $inspect = "new Promise(resolve=>{const start=performance.now(); function sample(){if(innerWidth!=$width && performance.now()-start<2000){requestAnimationFrame(sample);return} scrollTo(0,200);resolve([innerWidth,scrollY,document.body.innerText,window.ticks?.length])}requestAnimationFrame(sample)})"
        Send-BrowserCommand @{op='cdp';id=$tab;request=(10+$tab);method='Runtime.evaluate';params=@{expression=$inspect;returnByValue=$true;awaitPromise=$true}}
        $state = (Wait-BrowserEvent result | ConvertFrom-Json).result.value
        if ($tab -eq 1) { Write-Host "Browser animation frames during resize: $($state[3])" }
        $expected = if ($tab -eq 1) { '42' } else { 'Test' }
        if ($state[0] -ne $width -or $state[1] -ne 200 -or $state[2].Trim() -ne $expected) { throw "Bad pane state $state" }
    }
    Write-Host "60 resizes and two pane checks in $($watch.ElapsedMilliseconds) ms"
    Send-BrowserCommand @{op='close';id=2}
    Wait-BrowserEvent closed | Out-Null
    Send-BrowserCommand @{op='close';id=1}
    Wait-BrowserEvent closed | Out-Null
} finally {
    $listener.Stop()
    $p.StandardInput.Close()
    for ($i=0; !$p.HasExited -and $i -lt 200; $i++) {
        [Windows.Forms.Application]::DoEvents()
        Start-Sleep -Milliseconds 20
    }
    if (!$p.HasExited) { $p.Kill() }
    $parent.Dispose()
    if ($p.ExitCode) { throw "Host exit $($p.ExitCode): $($err.Result)" }
}
