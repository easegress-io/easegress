param(
    [Parameter(Mandatory=$true)][string]$Installer,
    [Parameter(Mandatory=$true)][string]$Result
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$root = Join-Path $env:TEMP "Easegress-package-$PID"
$env:EASEGRESS_DATA_DIR = Join-Path $root "state"
$installDir = Join-Path $root "installed"
$registry = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Internet Settings"
$original = (Get-ItemProperty -Path $registry -Name AutoConfigURL -ErrorAction SilentlyContinue).AutoConfigURL
$passed = @()
$process = $null
$token = $null
function Admin($path, $method, $body) {
    $arguments = @{Uri="http://127.0.0.1:19080/api$path";Method=$method;Headers=@{Authorization="Bearer $token"};UseBasicParsing=$true}
    if ($null -ne $body) {
        $arguments.ContentType='application/json'
        $arguments.Body=ConvertTo-Json -Depth 20 -InputObject $body -Compress
    }
    Invoke-RestMethod @arguments
}
try {
    New-Item -ItemType Directory $root -Force | Out-Null
    $setup=Start-Process -FilePath $Installer -ArgumentList @('/S',"/D=$installDir") -PassThru -Wait
    if ($setup.ExitCode -ne 0) { throw "NSIS installer exit code $($setup.ExitCode)" }
    $app=Get-ChildItem $installDir -Filter 'easegress-desktop.exe' -Recurse | Select-Object -First 1
    if (!$app) { throw "installed gateway executable is missing" }
    $passed += "NSIS installation"
    $process=Start-Process -FilePath $app.FullName -PassThru
    $deadline=(Get-Date).AddSeconds(120)
    while((Get-Date) -lt $deadline) {
        if(Test-Path (Join-Path $env:EASEGRESS_DATA_DIR 'admin.token')) {
            $token=(Get-Content (Join-Path $env:EASEGRESS_DATA_DIR 'admin.token') -Raw).Trim()
            try { $status=Admin "/status" "GET" $null; if ($status.version) { break } } catch {}
        }
        Start-Sleep -Milliseconds 500
    }
    if (!$status.version) { throw "installed desktop gateway did not start" }
    $passed += "installed native gateway startup"
    $enabled=Admin "/system-proxy" "POST" @{authorities=@("example.test")}
    if (!$enabled.enabled) { throw "system proxy not enabled" }
    $actual=(Get-ItemProperty -Path $registry -Name AutoConfigURL).AutoConfigURL
    if ($actual -ne "http://127.0.0.1:19082/proxy.pac") { throw "Windows PAC setting did not change" }
    $pac=(Invoke-WebRequest http://127.0.0.1:19082/proxy.pac -UseBasicParsing).Content
    if (!$pac.Contains("example.test")) { throw "PAC did not contain configured host" }
    $passed += "Windows Internet Settings and local PAC"
    $restored=Admin "/system-proxy/restore" "POST" @{}
    $actual=(Get-ItemProperty -Path $registry -Name AutoConfigURL -ErrorAction SilentlyContinue).AutoConfigURL
    if ($restored.enabled -or $actual -ne $original) { throw "previous Windows proxy setting was not restored" }
    $passed += "Windows system proxy restoration"
    $deadline=(Get-Date).AddSeconds(20)
    do { Start-Sleep -Milliseconds 300; $process.Refresh() } until ($process.MainWindowHandle -ne 0 -or (Get-Date) -gt $deadline)
    if ($process.MainWindowHandle -eq 0) { throw "WebView2 desktop window did not appear" }
    $passed += "visible WebView2 desktop window"
    @{passed=$passed} | ConvertTo-Json | Set-Content $Result
} catch {
    @{passed=$passed; error=$_.Exception.Message} | ConvertTo-Json | Set-Content $Result
    exit 1
} finally {
    if ($token) { try { Admin "/system-proxy/restore" "POST" @{} | Out-Null } catch {} }
    if ($process -and !$process.HasExited) { Stop-Process -Id $process.Id }
}
