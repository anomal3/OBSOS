# Звонок OBSOS через TURN (только relay-кандидаты) на этом ПК:
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\webrtc-test\run-relay.ps1
# Локальный coturn в Docker с REST-секретом, созданным на этот запуск (как
# `use-auth-secret` у Rupor): страница получает логин «срок:obsos» и пароль
# base64(HMAC-SHA1(секрет, логин)) в iceServers и iceTransportPolicy 'relay'.
# Секрет живёт в памяти этого скрипта и в контейнере, который удаляется в
# конце; файл команд с паролем стирается. Журнал — out-relay.log.
$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$env:PATH = 'C:\Program Files\Docker\Docker\resources\bin;' + $env:PATH
$secret = [guid]::NewGuid().ToString('N')
cmd /c "docker rm -f obsos-coturn "
docker run -d --name obsos-coturn -p 3478:3478/udp -p 49160-49200:49160-49200/udp coturn/coturn -n --log-file=stdout `
    --realm=obsos.test --use-auth-secret "--static-auth-secret=$secret" --min-port=49160 --max-port=49200 --no-tls | Out-Null
$user = "$([DateTimeOffset]::UtcNow.ToUnixTimeSeconds() + 3600):obsos"
$hmac = New-Object Security.Cryptography.HMACSHA1 (, [Text.Encoding]::UTF8.GetBytes($secret))
$pass = [Convert]::ToBase64String($hmac.ComputeHash([Text.Encoding]::UTF8.GetBytes($user)))
$query = 'turn=127.0.0.1:3478&u=' + [Uri]::EscapeDataString($user) + '&p=' + [Uri]::EscapeDataString($pass)
$http = Start-Process -PassThru -WindowStyle Minimized C:\Python314\python.exe -ArgumentList '-m', 'http.server', '8765', '--bind', '127.0.0.1' -WorkingDirectory $here
$env:OBSOS_MEDIA_AUTOALLOW = 'http://127.0.0.1:8765'
$env:OBSOS_MEDIA_STATS = '1'
$env:OBSOS_MEDIA_TEST_TONE = '440'
$control = Join-Path $here 'control-relay.txt'
@('wait 3000', "go http://127.0.0.1:8765/index.html?relay&$query", 'waitload', 'wait 25000', 'eval document.title',
  "eval document.getElementById('log').textContent", "shot $here\shot-relay.bmp", 'quit') | Set-Content -Encoding UTF8 $control
try {
    # obsos.exe - программа с окном: PowerShell её не ждёт, Start-Process -Wait ждёт.
    $exe = Join-Path $here '..\..\target\release\obsos.exe'
    Start-Process -Wait -NoNewWindow -FilePath $exe -ArgumentList '--profile', 'webrtc-relay', '--control', $control -RedirectStandardOutput (Join-Path $here 'out-relay.log') -RedirectStandardError (Join-Path $here 'err-relay.log')
} finally {
    Remove-Item -Force $control -ErrorAction SilentlyContinue
    Stop-Process -Id $http.Id -Force -ErrorAction SilentlyContinue
    cmd /c "docker logs obsos-coturn " | Select-String 'ALLOCATE processed, success|CHANNEL_BIND processed, success' | Select-Object -First 6
    cmd /c "docker rm -f obsos-coturn "
}
# Пароль не печатается: в журнале остаются только адрес сервера и итог.
Select-String -Path (Join-Path $here 'out-relay.log') -Pattern 'WEBRTC (OK|FAIL)|TURN 127|typ relay|typ host|speaker peak|rtp sent' | Select-Object -Last 12 | ForEach-Object { $_.Line -replace '&p=[^&\s"]+', '&p=***' }
